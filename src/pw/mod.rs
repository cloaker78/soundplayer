//! PipeWire graph manager. Runs on its own thread with a PipeWire main loop.
//!
//! What it builds (all owned by our client, with `object.linger = false`, so
//! PipeWire removes everything when we disconnect, even on a crash/SIGKILL):
//!
//! ```text
//!   [physical mic] ──(links, only while something records the vmic)──┐
//!                                                                    ▼
//!   [soundplayer_mic_feed stream] ──(links)──▶ [Soundplayer Virtual Mic]  (Audio/Source/Virtual,
//!                                            support.null-audio-sink) ──▶ Discord / games
//!   [soundplayer_speakers stream] ──(WirePlumber)──▶ headphones / speakers
//! ```
//!
//! PipeWire sums everything linked into the virtual mic's input ports, so the
//! mic passes through with zero added latency and no extra copies.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::context::ContextRc;
use pw::core::{CoreRc, PW_ID_CORE};
use pw::link::Link;
use pw::main_loop::MainLoopRc;
use pw::metadata::{Metadata, MetadataListener};
use pw::node::Node;
use pw::properties::{PropertiesBox, properties};
use pw::proxy::{ProxyListener, ProxyT};
use pw::registry::RegistryRc;
use pw::spa;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use pw::types::ObjectType;

use crate::audio::engine::{CHANNELS, Consumer, Engine, SAMPLE_RATE};
use crate::events::{Notifier, UiEvent};

pub const VMIC_NAME: &str = "soundplayer_virtual_mic";
pub const VMIC_DESC: &str = "Soundplayer Virtual Mic";
const SPK_NAME: &str = "soundplayer_speakers";
const FEED_NAME: &str = "soundplayer_mic_feed";
const APP_NAME: &str = "Soundplayer";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// PipeWire `node.name` (stable across reboots; what we persist).
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceList {
    pub sources: Vec<DeviceInfo>,
    pub sinks: Vec<DeviceInfo>,
    pub default_source: Option<String>,
    pub default_sink: Option<String>,
    pub vmic_present: bool,
    /// Something (Discord, a game…) is currently recording the virtual mic.
    pub vmic_in_use: bool,
    /// The physical mic currently mixed into the virtual mic, if any.
    pub active_mic: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub mic: Option<String>,
    pub output: Option<String>,
    pub latency_frames: u32,
}

enum Cmd {
    SetMic(Option<String>),
    SetOutput(Option<String>),
    Reconcile,
    Quit,
}

enum Outcome {
    Quit,
    Lost(String),
}

/// Handle to the PipeWire thread; cheap to share behind an `Arc`.
pub struct PwHandle {
    tx: pw::channel::Sender<Cmd>,
    quit: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PwHandle {
    pub fn spawn(engine: Arc<Engine>, settings: Settings, notifier: Notifier) -> Self {
        let (tx, rx) = pw::channel::channel();
        let quit = Arc::new(AtomicBool::new(false));
        let thread = {
            let tx = tx.clone();
            let quit = quit.clone();
            thread::Builder::new()
                .name("pipewire".into())
                .spawn(move || pw_thread(rx, tx, quit, engine, settings, notifier))
                .expect("spawn pipewire thread")
        };
        Self { tx, quit, thread: Mutex::new(Some(thread)) }
    }

    pub fn set_mic(&self, name: Option<String>) {
        let _ = self.tx.send(Cmd::SetMic(name));
    }

    pub fn set_output(&self, name: Option<String>) {
        let _ = self.tx.send(Cmd::SetOutput(name));
    }

    /// Tear down the virtual mic, links and streams, then stop the thread.
    /// Idempotent; waits at most ~2 s.
    pub fn shutdown(&self) {
        self.quit.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Cmd::Quit);
        let handle = self.thread.lock().unwrap().take();
        if let Some(h) = handle {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                log::warn!("PipeWire thread did not stop in time");
            }
        }
    }
}

fn pw_thread(
    mut rx: pw::channel::Receiver<Cmd>,
    tx: pw::channel::Sender<Cmd>,
    quit: Arc<AtomicBool>,
    engine: Arc<Engine>,
    mut settings: Settings,
    notifier: Notifier,
) {
    pw::init();
    let mut last_error: Option<String> = None;
    while !quit.load(Ordering::SeqCst) {
        let (r, outcome) = session(rx, tx.clone(), &engine, &mut settings, &notifier);
        rx = r;
        match outcome {
            Outcome::Quit => break,
            Outcome::Lost(msg) => {
                if last_error.as_deref() != Some(&msg) {
                    log::error!("{msg}; retrying");
                    notifier.send(UiEvent::PipeWireStatus(Err(msg.clone())));
                    last_error = Some(msg);
                }
                // Reconnect (e.g. after `systemctl --user restart pipewire`).
                for _ in 0..20 {
                    if quit.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    log::info!("PipeWire thread stopped");
}

// ---------------------------------------------------------------------------
// Graph model
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct NodeInfo {
    name: String,
    description: String,
    media_class: String,
}

#[derive(Debug)]
struct PortInfo {
    node: u32,
    output: bool,
    channel: String,
    monitor: bool,
}

#[derive(Debug)]
struct LinkInfo {
    out_node: u32,
    out_port: u32,
    in_port: u32,
}

struct WantLink {
    out_node: u32,
    out_port: u32,
    in_node: u32,
    in_port: u32,
}

type LinkKey = (u32, u32);

#[derive(Default)]
struct Graph {
    settings: Option<Settings>,
    nodes: HashMap<u32, NodeInfo>,
    ports: HashMap<u32, PortInfo>,
    links: HashMap<u32, LinkInfo>,
    default_source: Option<String>,
    default_sink: Option<String>,
    /// Links we created. Dropping the proxy destroys the link (no linger).
    our_links: HashMap<LinkKey, (ProxyListener, Link)>,
    /// Links that failed recently; not retried for a few seconds.
    backoff: HashMap<LinkKey, Instant>,
    reconcile_pending: bool,
    last_sent: Option<DeviceList>,
}

fn is_source(n: &NodeInfo) -> bool {
    n.media_class.starts_with("Audio/Source") || n.media_class == "Audio/Duplex"
}

fn is_sink(n: &NodeInfo) -> bool {
    n.media_class.starts_with("Audio/Sink") || n.media_class == "Audio/Duplex"
}

/// Sort key so ports pair up FL→FL, FR→FR regardless of registry order.
fn channel_rank(ch: &str) -> u32 {
    match ch {
        "MONO" | "FL" | "AUX0" => 0,
        "FR" | "AUX1" => 1,
        _ => 2,
    }
}

impl Graph {
    fn settings(&self) -> &Settings {
        self.settings.as_ref().expect("settings set at session start")
    }

    fn add_global(&mut self, g: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) -> bool {
        let Some(props) = g.props else { return false };
        let get = |k: &str| props.get(k).map(str::to_owned);
        let num = |k: &str| props.get(k).and_then(|v| v.parse::<u32>().ok());
        match g.type_ {
            ObjectType::Node => {
                let name = get("node.name").unwrap_or_default();
                let description = get("node.description").or_else(|| get("node.nick")).unwrap_or_else(|| name.clone());
                let media_class = get("media.class").unwrap_or_default();
                self.nodes.insert(g.id, NodeInfo { name, description, media_class });
                true
            }
            ObjectType::Port => {
                let Some(node) = num("node.id") else { return false };
                self.ports.insert(
                    g.id,
                    PortInfo {
                        node,
                        output: props.get("port.direction") == Some("out"),
                        channel: get("audio.channel").unwrap_or_default(),
                        monitor: props.get("port.monitor") == Some("true"),
                    },
                );
                true
            }
            ObjectType::Link => {
                let (Some(out_node), Some(out_port), Some(in_port)) =
                    (num("link.output.node"), num("link.output.port"), num("link.input.port"))
                else {
                    return false;
                };
                self.links.insert(g.id, LinkInfo { out_node, out_port, in_port });
                true
            }
            _ => false,
        }
    }

    fn remove_global(&mut self, id: u32) -> bool {
        self.nodes.remove(&id).is_some() || self.ports.remove(&id).is_some() || self.links.remove(&id).is_some()
    }

    fn node_by_name(&self, name: &str) -> Option<u32> {
        self.nodes.iter().find(|(_, n)| n.name == name).map(|(id, _)| *id)
    }

    fn ports_of(&self, node: u32, output: bool) -> Vec<(u32, &PortInfo)> {
        let mut v: Vec<(u32, &PortInfo)> = self
            .ports
            .iter()
            .filter(|(_, p)| p.node == node && p.output == output && !p.monitor)
            .map(|(id, p)| (*id, p))
            .collect();
        v.sort_by_key(|(id, p)| (channel_rank(&p.channel), *id));
        v
    }

    fn vmic_in_use(&self, vmic: u32) -> bool {
        self.links.values().any(|l| l.out_node == vmic)
    }

    /// The physical mic to mix in: the configured one if present, else the
    /// system default source (unless that is our own virtual mic), else the
    /// first hardware source.
    fn resolve_mic(&self, vmic: u32) -> Option<u32> {
        let pick = |name: &str| {
            self.nodes.iter().find(|(id, n)| **id != vmic && n.name == name && is_source(n)).map(|(id, _)| *id)
        };
        if let Some(id) = self.settings().mic.as_deref().and_then(pick) {
            return Some(id);
        }
        if let Some(id) = self.default_source.as_deref().filter(|d| *d != VMIC_NAME).and_then(pick) {
            return Some(id);
        }
        self.nodes
            .iter()
            .filter(|(id, n)| **id != vmic && n.media_class == "Audio/Source")
            .min_by_key(|(id, _)| **id)
            .map(|(id, _)| *id)
    }

    fn connect_ports(&self, src_node: u32, dst_node: u32, out: &mut Vec<WantLink>) {
        let src = self.ports_of(src_node, true);
        let dst = self.ports_of(dst_node, false);
        if src.is_empty() || dst.is_empty() {
            return;
        }
        for (i, (dst_id, dst_port)) in dst.iter().enumerate() {
            let (src_id, _) = if src.len() == 1 {
                src[0] // mono mic → both channels
            } else {
                *src.iter().find(|(_, p)| p.channel == dst_port.channel).unwrap_or(&src[i % src.len()])
            };
            out.push(WantLink { out_node: src_node, out_port: src_id, in_node: dst_node, in_port: *dst_id });
        }
    }

    fn desired_links(&self) -> Vec<WantLink> {
        let mut out = Vec::new();
        let Some(vmic) = self.node_by_name(VMIC_NAME) else { return out };
        if let Some(feed) = self.node_by_name(FEED_NAME) {
            self.connect_ports(feed, vmic, &mut out);
        }
        // Only open the physical mic while someone actually records the
        // virtual mic, like a real device: no idle mic capture, BT headsets
        // aren't forced into headset profile, the mic LED stays off.
        if self.vmic_in_use(vmic)
            && let Some(mic) = self.resolve_mic(vmic)
        {
            self.connect_ports(mic, vmic, &mut out);
        }
        out
    }

    fn reconcile(&mut self, core: &CoreRc, failed: &Rc<RefCell<Vec<LinkKey>>>) {
        let now = Instant::now();
        for key in failed.borrow_mut().drain(..) {
            self.our_links.remove(&key);
            self.backoff.insert(key, now + Duration::from_secs(5));
        }
        self.backoff.retain(|_, until| *until > now);

        let desired = self.desired_links();
        let keys: HashSet<LinkKey> = desired.iter().map(|l| (l.out_port, l.in_port)).collect();
        self.our_links.retain(|k, _| keys.contains(k));
        let existing: HashSet<LinkKey> = self.links.values().map(|l| (l.out_port, l.in_port)).collect();

        for l in desired {
            let key = (l.out_port, l.in_port);
            if self.our_links.contains_key(&key) || existing.contains(&key) || self.backoff.contains_key(&key) {
                continue;
            }
            let props = properties! {
                "link.output.node" => l.out_node.to_string(),
                "link.output.port" => l.out_port.to_string(),
                "link.input.node" => l.in_node.to_string(),
                "link.input.port" => l.in_port.to_string(),
                *pw::keys::OBJECT_LINGER => "false",
            };
            match core.create_object::<Link>("link-factory", &props) {
                Ok(link) => {
                    let failed = failed.clone();
                    let listener = link
                        .upcast_ref()
                        .add_listener_local()
                        .error(move |_seq, res, msg| {
                            log::warn!("link {key:?} failed: {msg} ({res})");
                            failed.borrow_mut().push(key);
                        })
                        .register();
                    self.our_links.insert(key, (listener, link));
                }
                Err(e) => {
                    log::warn!("creating link {key:?}: {e}");
                    self.backoff.insert(key, now + Duration::from_secs(5));
                }
            }
        }
    }

    fn device_list(&self) -> DeviceList {
        let mut sources: Vec<DeviceInfo> = self
            .nodes
            .values()
            .filter(|n| is_source(n) && n.name != VMIC_NAME)
            .map(|n| DeviceInfo { name: n.name.clone(), description: n.description.clone() })
            .collect();
        let mut sinks: Vec<DeviceInfo> = self
            .nodes
            .values()
            .filter(|n| is_sink(n))
            .map(|n| DeviceInfo { name: n.name.clone(), description: n.description.clone() })
            .collect();
        sources.sort_by(|a, b| a.description.cmp(&b.description));
        sinks.sort_by(|a, b| a.description.cmp(&b.description));
        let vmic = self.node_by_name(VMIC_NAME);
        let in_use = vmic.is_some_and(|v| self.vmic_in_use(v));
        let active_mic = vmic
            .filter(|_| in_use)
            .and_then(|v| self.resolve_mic(v))
            .and_then(|id| self.nodes.get(&id))
            .map(|n| n.description.clone());
        DeviceList {
            sources,
            sinks,
            default_source: self.default_source.clone(),
            default_sink: self.default_sink.clone(),
            vmic_present: vmic.is_some(),
            vmic_in_use: in_use,
            active_mic,
        }
    }
}

/// `{"name":"alsa_input.…"}` → `alsa_input.…`
fn parse_default_name(value: Option<&str>) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(value?).ok()?;
    v.get("name")?.as_str().map(str::to_owned)
}

// ---------------------------------------------------------------------------
// Streams
// ---------------------------------------------------------------------------

struct OutStream {
    _listener: StreamListener<()>,
    stream: StreamRc,
}

impl Drop for OutStream {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
    }
}

fn format_pod() -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(CHANNELS as u32);
    let mut pos = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(pos);
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )
    .expect("serialize audio format")
    .0
    .into_inner()
}

fn create_stream(
    core: &CoreRc,
    engine: &Arc<Engine>,
    which: Consumer,
    settings: &Settings,
    notifier: &Notifier,
) -> Result<OutStream, pw::Error> {
    let mut props: PropertiesBox = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::APP_NAME => APP_NAME,
        // Small quantum = low trigger latency (256 frames ≈ 5.3 ms at 48 kHz).
        *pw::keys::NODE_LATENCY => format!("{}/{}", settings.latency_frames, SAMPLE_RATE),
        // Keep our timeline running even when the output isn't linked, so
        // both outputs stay in step and progress never stalls.
        *pw::keys::NODE_ALWAYS_PROCESS => "true",
    };

    let flags = match which {
        Consumer::Speakers => {
            props.insert(*pw::keys::NODE_NAME, SPK_NAME);
            props.insert(*pw::keys::NODE_DESCRIPTION, "Soundplayer (headphones)");
            props.insert(*pw::keys::MEDIA_ROLE, "Game");
            if let Some(target) = &settings.output {
                props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
            }
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS
        }
        Consumer::Mic => {
            props.insert(*pw::keys::NODE_NAME, FEED_NAME);
            props.insert(*pw::keys::NODE_DESCRIPTION, "Soundplayer (virtual mic feed)");
            // We link this one ourselves; WirePlumber must leave it alone.
            props.insert(*pw::keys::NODE_AUTOCONNECT, "false");
            // Expose one mono f32 port per channel (FL/FR), matching the
            // virtual mic's input ports, without waiting for a session manager.
            props.insert(
                "adapter.auto-port-config",
                "{ mode = dsp monitor = false control = false position = preserve }",
            );
            StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS
        }
    };
    let name = if which == Consumer::Speakers { SPK_NAME } else { FEED_NAME };
    let stream = StreamRc::new(core.clone(), name, props)?;

    let engine_rt = engine.clone();
    let mut state = engine.render_state(which);
    let notifier = notifier.clone();
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, old, new| {
            log::debug!("{name}: {old:?} -> {new:?}");
            if let StreamState::Error(e) = &new {
                notifier.send(UiEvent::PipeWireStatus(Err(format!("{name}: {e}"))));
            }
        })
        .process(move |stream, _| {
            // RT thread: no locks, no allocation.
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let requested = buffer.requested() as usize;
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else { return };
            let stride = CHANNELS * std::mem::size_of::<f32>();
            let mut frames = 0;
            if let Some(bytes) = data.data() {
                let max = bytes.len() / stride;
                frames = if requested > 0 { requested.min(max) } else { max };
                let bytes = &mut bytes[..frames * stride];
                // SAFETY: every bit pattern is a valid f32; PipeWire buffers
                // are at least 16-byte aligned, `prefix` is checked anyway.
                let (prefix, samples, _) = unsafe { bytes.align_to_mut::<f32>() };
                if prefix.is_empty() && samples.len() >= frames * CHANNELS {
                    engine_rt.render(&mut state, &mut samples[..frames * CHANNELS]);
                } else {
                    bytes.fill(0);
                }
            }
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = (frames * stride) as u32;
        })
        .register()?;

    let pod = format_pod();
    let mut params = [spa::pod::Pod::from_bytes(&pod).expect("valid pod")];
    stream.connect(spa::utils::Direction::Output, None, flags, &mut params)?;
    Ok(OutStream { _listener: listener, stream })
}

fn create_vmic(core: &CoreRc) -> Result<Node, pw::Error> {
    core.create_object::<Node>(
        "adapter",
        &properties! {
            *pw::keys::FACTORY_NAME => "support.null-audio-sink",
            *pw::keys::NODE_NAME => VMIC_NAME,
            *pw::keys::NODE_DESCRIPTION => VMIC_DESC,
            "node.nick" => VMIC_DESC,
            *pw::keys::MEDIA_CLASS => "Audio/Source/Virtual",
            "audio.channels" => "2",
            "audio.position" => "[ FL FR ]",
            // Never become the system default by surprise, never drive the
            // graph when a real device can.
            "priority.session" => "100",
            "priority.driver" => "100",
            "device.icon-name" => "audio-input-microphone",
            // Destroyed automatically when this client goes away.
            *pw::keys::OBJECT_LINGER => "false",
        },
    )
}

// ---------------------------------------------------------------------------
// Session: one connection to the PipeWire daemon
// ---------------------------------------------------------------------------

fn schedule(graph: &Rc<RefCell<Graph>>, tx: &pw::channel::Sender<Cmd>) {
    let mut g = graph.borrow_mut();
    if !g.reconcile_pending {
        g.reconcile_pending = true;
        let _ = tx.send(Cmd::Reconcile);
    }
}

fn session(
    rx: pw::channel::Receiver<Cmd>,
    tx: pw::channel::Sender<Cmd>,
    engine: &Arc<Engine>,
    settings: &mut Settings,
    notifier: &Notifier,
) -> (pw::channel::Receiver<Cmd>, Outcome) {
    let mainloop = match MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => return (rx, Outcome::Lost(format!("PipeWire main loop: {e}"))),
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(e) => return (rx, Outcome::Lost(format!("PipeWire context: {e}"))),
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(e) => return (rx, Outcome::Lost(format!("cannot connect to PipeWire: {e}"))),
    };
    let registry: RegistryRc = match core.get_registry_rc() {
        Ok(r) => r,
        Err(e) => return (rx, Outcome::Lost(format!("PipeWire registry: {e}"))),
    };

    let outcome: Rc<RefCell<Option<Outcome>>> = Rc::new(RefCell::new(None));
    let graph = Rc::new(RefCell::new(Graph { settings: Some(settings.clone()), ..Default::default() }));
    let failed: Rc<RefCell<Vec<LinkKey>>> = Rc::new(RefCell::new(Vec::new()));
    let metadata: Rc<RefCell<Option<(MetadataListener, Metadata)>>> = Rc::new(RefCell::new(None));

    let _core_listener = core
        .add_listener_local()
        .error({
            let ml = mainloop.downgrade();
            let outcome = outcome.clone();
            move |id, _seq, res, msg| {
                if id == PW_ID_CORE {
                    *outcome.borrow_mut() = Some(Outcome::Lost(format!("PipeWire connection lost: {msg} ({res})")));
                    if let Some(ml) = ml.upgrade() {
                        ml.quit();
                    }
                } else {
                    log::warn!("PipeWire error on object {id}: {msg} ({res})");
                }
            }
        })
        .register();

    let _registry_listener = registry
        .add_listener_local()
        .global({
            let graph = graph.clone();
            let tx = tx.clone();
            let reg = registry.downgrade();
            let metadata = metadata.clone();
            move |g| {
                if g.type_ == ObjectType::Metadata {
                    let is_default = g.props.and_then(|p| p.get("metadata.name")) == Some("default");
                    if !is_default || metadata.borrow().is_some() {
                        return;
                    }
                    let Some(reg) = reg.upgrade() else { return };
                    match reg.bind::<Metadata, _>(g) {
                        Ok(md) => {
                            let graph = graph.clone();
                            let tx = tx.clone();
                            let listener = md
                                .add_listener_local()
                                .property(move |subject, key, _type, value| {
                                    if subject != PW_ID_CORE {
                                        return 0;
                                    }
                                    {
                                        let mut gr = graph.borrow_mut();
                                        match key {
                                            Some("default.audio.source") => {
                                                gr.default_source = parse_default_name(value)
                                            }
                                            Some("default.audio.sink") => gr.default_sink = parse_default_name(value),
                                            None => {
                                                gr.default_source = None;
                                                gr.default_sink = None;
                                            }
                                            _ => return 0,
                                        }
                                    }
                                    schedule(&graph, &tx);
                                    0
                                })
                                .register();
                            *metadata.borrow_mut() = Some((listener, md));
                        }
                        Err(e) => log::warn!("binding default metadata: {e}"),
                    }
                    return;
                }
                let changed = graph.borrow_mut().add_global(g);
                if changed {
                    schedule(&graph, &tx);
                }
            }
        })
        .global_remove({
            let graph = graph.clone();
            let tx = tx.clone();
            move |id| {
                let changed = graph.borrow_mut().remove_global(id);
                if changed {
                    schedule(&graph, &tx);
                }
            }
        })
        .register();

    // The virtual microphone itself.
    let vmic = match create_vmic(&core) {
        Ok(n) => n,
        Err(e) => return (rx, Outcome::Lost(format!("creating virtual mic: {e}"))),
    };
    let _vmic_listener = vmic
        .upcast_ref()
        .add_listener_local()
        .error({
            let notifier = notifier.clone();
            move |_seq, res, msg| {
                log::error!("virtual mic: {msg} ({res})");
                notifier.send(UiEvent::PipeWireStatus(Err(format!("virtual mic: {msg}"))));
            }
        })
        .register();

    let speakers: Rc<RefCell<Option<OutStream>>> = Rc::new(RefCell::new(None));
    let feed: Rc<RefCell<Option<OutStream>>> = Rc::new(RefCell::new(None));
    for (which, slot) in [(Consumer::Speakers, &speakers), (Consumer::Mic, &feed)] {
        match create_stream(&core, engine, which, settings, notifier) {
            Ok(s) => *slot.borrow_mut() = Some(s),
            Err(e) => {
                let msg = format!("creating {which:?} stream: {e}");
                log::error!("{msg}");
                notifier.send(UiEvent::PipeWireStatus(Err(msg)));
            }
        }
    }
    if speakers.borrow().is_some() && feed.borrow().is_some() {
        notifier.send(UiEvent::PipeWireStatus(Ok(())));
    }

    let attached = rx.attach(mainloop.loop_(), {
        let graph = graph.clone();
        let core = core.clone();
        let engine = engine.clone();
        let notifier = notifier.clone();
        let failed = failed.clone();
        let outcome = outcome.clone();
        let ml = mainloop.downgrade();
        let speakers = speakers.clone();
        move |cmd| match cmd {
            Cmd::Reconcile => {
                let list = {
                    let mut g = graph.borrow_mut();
                    g.reconcile_pending = false;
                    g.reconcile(&core, &failed);
                    let list = g.device_list();
                    if g.last_sent.as_ref() == Some(&list) {
                        None
                    } else {
                        g.last_sent = Some(list.clone());
                        Some(list)
                    }
                };
                if let Some(list) = list {
                    notifier.send(UiEvent::Devices(list));
                }
            }
            Cmd::SetMic(name) => {
                let mut g = graph.borrow_mut();
                if let Some(s) = g.settings.as_mut() {
                    s.mic = name;
                }
                g.reconcile(&core, &failed);
            }
            Cmd::SetOutput(name) => {
                let settings = {
                    let mut g = graph.borrow_mut();
                    let s = g.settings.as_mut().expect("settings");
                    s.output = name;
                    s.clone()
                };
                // Re-create the headphone stream with the new target; the new
                // stream resumes the current sound where it was.
                speakers.borrow_mut().take();
                match create_stream(&core, &engine, Consumer::Speakers, &settings, &notifier) {
                    Ok(s) => *speakers.borrow_mut() = Some(s),
                    Err(e) => notifier.send(UiEvent::PipeWireStatus(Err(format!("output stream: {e}")))),
                }
            }
            Cmd::Quit => {
                *outcome.borrow_mut() = Some(Outcome::Quit);
                if let Some(ml) = ml.upgrade() {
                    ml.quit();
                }
            }
        }
    });

    log::info!("PipeWire connected; virtual mic \"{VMIC_DESC}\" created");
    mainloop.run();

    // Orderly teardown: links → streams → virtual mic. (PipeWire would also
    // remove them on disconnect since nothing lingers.)
    if let Some(s) = graph.borrow().settings.clone() {
        *settings = s;
    }
    graph.borrow_mut().our_links.clear();
    speakers.borrow_mut().take();
    feed.borrow_mut().take();
    drop(_vmic_listener);
    drop(vmic);
    metadata.borrow_mut().take();
    // Push the destroy messages out before disconnecting.
    if core.sync(0).is_ok() {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
    }

    let rx = attached.deattach();
    let outcome = outcome.borrow_mut().take().unwrap_or(Outcome::Quit);
    (rx, outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::engine::{Clip, OutputMode};
    use std::process::Command;

    /// Live end-to-end check against the running PipeWire daemon: creates the
    /// virtual mic, records it with `pw-record` (which makes it "in use", so the
    /// physical mic gets linked in), triggers a 1 kHz tone in Mic-only mode and
    /// verifies the tone arrives in the recording.
    /// Run: `cargo test -- --ignored live_virtual_mic --nocapture`
    /// (with the app itself closed, since node names are shared).
    #[test]
    #[ignore]
    fn live_virtual_mic() {
        let (notifier, rx) = Notifier::new();
        let engine = Arc::new(Engine::new(1.0, OutputMode::MicOnly));
        let settings = Settings { mic: None, output: None, latency_frames: 256 };
        let pw = PwHandle::spawn(engine.clone(), settings, notifier);

        let wait_devices = |pred: &dyn Fn(&DeviceList) -> bool, what: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(UiEvent::Devices(d)) if pred(&d) => return d,
                    _ if Instant::now() > deadline => panic!("timed out waiting for {what}"),
                    _ => {}
                }
            }
        };
        wait_devices(&|d| d.vmic_present, "virtual mic");

        let out = std::env::temp_dir().join("soundplayer-live-test.wav");
        let _ = std::fs::remove_file(&out);
        let mut rec = Command::new("pw-record")
            .args(["--target", VMIC_NAME, "--rate", "48000", "--channels", "2", "--format", "f32"])
            .arg(&out)
            .spawn()
            .expect("pw-record");
        let d = wait_devices(&|d| d.vmic_in_use, "virtual mic in use");
        println!("virtual mic in use; mixing physical mic: {:?}", d.active_mic);
        std::thread::sleep(Duration::from_millis(300));

        let tone: Vec<f32> = (0..48_000)
            .flat_map(|i| {
                let s = (i as f32 * std::f32::consts::TAU * 1000.0 / 48_000.0).sin() * 0.5;
                [s, s]
            })
            .collect();
        engine.start(1, Arc::new(Clip { samples: tone }));
        std::thread::sleep(Duration::from_millis(1300));
        assert!(!engine.state().active(), "tone should have finished");

        // SIGINT lets pw-record finalise the WAV header.
        unsafe { libc::kill(rec.id() as i32, libc::SIGINT) };
        let _ = rec.wait();
        pw.shutdown();

        let clip = crate::audio::decoder::decode_file(&out).expect("decode recording");
        let win = 960; // 20 ms
        let rms: Vec<f32> = clip
            .samples
            .chunks(win * 2)
            .map(|c| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt())
            .collect();
        let loud = rms.iter().filter(|r| **r > 0.25).count();
        println!(
            "recorded {} ms; windows with tone: {loud} ({} ms); max rms {:.3}",
            clip.duration_ms(),
            loud * 20,
            rms.iter().cloned().fold(0.0, f32::max)
        );
        assert!(loud * 20 >= 900, "expected ~1 s of tone in the virtual mic");
    }
}
