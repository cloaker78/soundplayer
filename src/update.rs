//! Self-update from GitHub.
//!
//! CI builds an AppImage for every push to `main` that touches code and
//! publishes it as the `continuous` release. Shortly after start and then every
//! few hours, this compares the commit the running binary was built from
//! ([`COMMIT`]) with the release's commit, and acts only when GitHub says the
//! release is strictly ahead of it (so nothing is ever downgraded):
//!
//! - **Running as the AppImage:** download the new file next to the old one,
//!   check its size, SHA-256 and AppImage header, and atomically rename it over
//!   the old file. The running copy keeps the old file open, so it is
//!   unaffected. The new build starts on the next launch, or right away via
//!   *Restart*.
//! - **Anything else** (a source build): only report how many commits are new.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::events::{Notifier, UiEvent};

pub const REPO: &str = "cloaker78/soundplayer";
const RELEASE_TAG: &str = "continuous";
pub const ASSET: &str = "Soundplayer-x86_64.AppImage";
/// Full SHA of the commit this binary was built from (set by `build.rs`); "" if unknown.
pub const COMMIT: &str = env!("SOUNDPLAYER_COMMIT");

const FIRST_CHECK: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const MAX_COMMITS_LISTED: usize = 20;

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Status {
    /// Not checked yet (or automatic checks are off).
    #[default]
    Idle,
    Checking,
    UpToDate,
    /// Downloading the new AppImage; fraction done.
    Downloading(f32),
    /// The new AppImage replaced this one on disk; restart to run it.
    Installed,
    /// Newer commits exist, but this copy can't replace itself (source build).
    Available,
    Failed(String),
}

#[derive(Debug, Clone, Default)]
pub struct UpdateState {
    pub status: Status,
    /// How many commits the release is ahead of this build.
    pub behind_by: u32,
    /// First lines of those commits' messages, newest first.
    pub commits: Vec<String>,
}

enum Cmd {
    CheckNow,
    SetAuto(bool),
}

/// Handle to the `updater` thread.
#[derive(Clone)]
pub struct Updater {
    tx: Sender<Cmd>,
}

impl Updater {
    /// `auto`: check on start and periodically; otherwise only on [`Self::check_now`].
    pub fn spawn(auto: bool, notifier: Notifier) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::Builder::new()
            .name("updater".into())
            .spawn(move || run(rx, auto, notifier))
            .expect("spawn updater thread");
        Self { tx }
    }

    pub fn check_now(&self) {
        let _ = self.tx.send(Cmd::CheckNow);
    }

    /// Turning automatic updates on also checks right away.
    pub fn set_auto(&self, on: bool) {
        let _ = self.tx.send(Cmd::SetAuto(on));
    }
}

fn run(rx: Receiver<Cmd>, mut auto: bool, notifier: Notifier) {
    let mut checker = Checker::new(notifier);
    let mut next = Instant::now() + FIRST_CHECK;
    loop {
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(Cmd::CheckNow) => {}
            Ok(Cmd::SetAuto(on)) => {
                auto = on;
                if !on {
                    continue;
                }
            }
            // Builds that don't know their commit can't compare; don't nag.
            Err(RecvTimeoutError::Timeout) if auto && !COMMIT.is_empty() => {}
            Err(RecvTimeoutError::Timeout) => {
                next = Instant::now() + CHECK_EVERY;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
        checker.check();
        next = Instant::now() + CHECK_EVERY;
    }
}

// ---- GitHub API -------------------------------------------------------------------

#[derive(Deserialize)]
struct Release {
    target_commitish: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    browser_download_url: String,
    /// "sha256:<hex>"; GitHub fills it in for uploads since mid-2025.
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

#[derive(Deserialize)]
struct Compare {
    /// "ahead" when the head (the release) has commits the base (we) lack.
    status: String,
    ahead_by: u32,
    commits: Vec<CompareCommit>,
}

#[derive(Deserialize)]
struct CompareCommit {
    commit: CommitDetail,
}

#[derive(Deserialize)]
struct CommitDetail {
    message: String,
}

fn full_sha(s: &str) -> Option<String> {
    (s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

struct Checker {
    agent: ureq::Agent,
    notifier: Notifier,
    state: UpdateState,
    /// Release commit already swapped in on disk (so it isn't downloaded twice).
    installed: Option<String>,
}

impl Checker {
    fn new(notifier: Notifier) -> Self {
        let agent = ureq::Agent::config_builder()
            .user_agent(concat!("soundplayer/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .build()
            .into();
        Self { agent, notifier, state: UpdateState::default(), installed: None }
    }

    fn publish(&self) {
        self.notifier.send(UiEvent::Update(self.state.clone()));
    }

    fn set_status(&mut self, status: Status) {
        self.state.status = status;
        self.publish();
    }

    fn check(&mut self) {
        self.set_status(Status::Checking);
        let status = self.try_check().unwrap_or_else(|e| {
            log::warn!("update check failed: {e:#}");
            Status::Failed(format!("{e:#}"))
        });
        if status == Status::UpToDate {
            self.state.behind_by = 0;
            self.state.commits.clear();
        }
        self.set_status(status);
    }

    fn try_check(&mut self) -> Result<Status> {
        ensure!(!COMMIT.is_empty(), "this build doesn't know which commit it was built from");
        let api = format!("https://api.github.com/repos/{REPO}");
        // 404 also covers the few seconds while CI swaps the release.
        let Some(release) = self.get_json::<Release>(&format!("{api}/releases/tags/{RELEASE_TAG}"))? else {
            return Ok(Status::UpToDate);
        };
        let latest = match full_sha(&release.target_commitish) {
            Some(sha) => sha,
            None => {
                let c = self.get_json::<Commit>(&format!("{api}/commits/{RELEASE_TAG}"))?;
                c.and_then(|c| full_sha(&c.sha)).ok_or_else(|| anyhow!("can't tell which commit the release is"))?
            }
        };
        if latest == COMMIT {
            return Ok(Status::UpToDate);
        }
        if self.installed.as_deref() == Some(latest.as_str()) {
            return Ok(Status::Installed);
        }
        // 404 here: our commit isn't on GitHub (a local, unpushed build).
        let Some(cmp) = self.get_json::<Compare>(&format!("{api}/compare/{COMMIT}...{latest}"))? else {
            return Ok(Status::UpToDate);
        };
        if cmp.status != "ahead" {
            log::info!("update: release {} is {} this build, not ahead; keeping it", short(&latest), cmp.status);
            return Ok(Status::UpToDate);
        }
        self.state.behind_by = cmp.ahead_by;
        self.state.commits = cmp
            .commits
            .iter()
            .rev()
            .take(MAX_COMMITS_LISTED)
            .map(|c| c.commit.message.lines().next().unwrap_or_default().to_string())
            .collect();

        let Some(target) = appimage_path() else {
            log::info!("update: {} new commit(s) on GitHub (source build, not updating itself)", cmp.ahead_by);
            return Ok(Status::Available);
        };
        let asset =
            release.assets.iter().find(|a| a.name == ASSET).ok_or_else(|| anyhow!("the release has no {ASSET} yet"))?;
        log::info!(
            "update: {} new commit(s); replacing {} ({} → {})",
            cmp.ahead_by,
            target.display(),
            short(COMMIT),
            short(&latest)
        );
        self.download(asset, &target)?;
        log::info!("update: installed {}; it starts on the next launch", short(&latest));
        self.installed = Some(latest);
        Ok(Status::Installed)
    }

    /// GET a GitHub API URL; `None` for 404.
    fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<Option<T>> {
        let resp = self
            .agent
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .call();
        let mut resp = match resp {
            Err(ureq::Error::StatusCode(404)) => return Ok(None),
            Err(ureq::Error::StatusCode(403 | 429)) => bail!("GitHub's rate limit was hit; trying again later"),
            r => r.context("can't reach GitHub")?,
        };
        let text = resp.body_mut().with_config().limit(16 << 20).read_to_string().context("reading GitHub's reply")?;
        Ok(Some(serde_json::from_str(&text).context("unexpected reply from GitHub")?))
    }

    fn download(&mut self, asset: &Asset, target: &Path) -> Result<()> {
        let dir = target.parent().ok_or_else(|| anyhow!("{} has no folder", target.display()))?;
        // Same folder, so the final rename is atomic.
        let tmp = dir.join(format!(".{ASSET}.download"));
        let result = self.download_to(asset, &tmp, target);
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn download_to(&mut self, asset: &Asset, tmp: &Path, target: &Path) -> Result<()> {
        let mut file = File::create(tmp).with_context(|| format!("can't write next to {}", target.display()))?;
        self.set_status(Status::Downloading(0.0));
        let mut resp = self.agent.get(&asset.browser_download_url).call().context("downloading the update")?;
        let mut body = resp.body_mut().with_config().limit(asset.size).reader();

        let mut sha = Sha256::new();
        let mut head = Vec::with_capacity(16);
        let mut buf = vec![0u8; 1 << 16];
        let mut got = 0u64;
        let mut shown = Instant::now();
        loop {
            let n = body.read(&mut buf).context("downloading the update")?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            let need = 16 - head.len();
            head.extend_from_slice(&chunk[..n.min(need)]);
            sha.update(chunk);
            file.write_all(chunk).context("saving the update")?;
            got += n as u64;
            if shown.elapsed() > Duration::from_millis(250) {
                shown = Instant::now();
                self.set_status(Status::Downloading(got as f32 / asset.size.max(1) as f32));
            }
        }
        ensure!(got == asset.size, "download incomplete ({got} of {} bytes)", asset.size);
        if let Some(want) = asset.digest.as_deref().and_then(|d| d.strip_prefix("sha256:")) {
            let have: String = sha.finalize().iter().map(|b| format!("{b:02x}")).collect();
            ensure!(have.eq_ignore_ascii_case(want), "download corrupted (SHA-256 mismatch)");
        }
        // ELF magic, then the AppImage type 2 marker "AI\x02" at offset 8.
        ensure!(head.starts_with(b"\x7fELF") && head.get(8..11) == Some(b"AI\x02"), "the download isn't an AppImage");
        file.sync_all().context("saving the update")?;
        drop(file);

        // Keep the old file's mode; just make sure its owner can still run it.
        let mode = fs::metadata(target).map(|m| m.permissions().mode() & 0o7777).unwrap_or(0o755) | 0o100;
        fs::set_permissions(tmp, fs::Permissions::from_mode(mode)).context("making the update executable")?;
        fs::rename(tmp, target).with_context(|| format!("replacing {}", target.display()))?;
        Ok(())
    }
}

// ---- AppImage --------------------------------------------------------------------

/// The AppImage file this process runs from. Only when we really run inside
/// it: an `APPIMAGE` variable inherited from some other AppImage must never
/// make us overwrite that one.
fn appimage_path() -> Option<PathBuf> {
    let image = PathBuf::from(std::env::var_os("APPIMAGE")?);
    let appdir = PathBuf::from(std::env::var_os("APPDIR")?);
    let exe = std::env::current_exe().ok()?;
    (image.is_absolute() && image.is_file() && exe.starts_with(&appdir)).then_some(image)
}

pub fn is_appimage() -> bool {
    appimage_path().is_some()
}

static RESTART: AtomicBool = AtomicBool::new(false);

/// Ask `main` to start the (updated) AppImage again once it has shut down.
pub fn request_restart() {
    RESTART.store(true, Ordering::SeqCst);
}

/// Call after shutdown, with the single-instance lock released.
pub fn relaunch_if_requested() {
    if !RESTART.load(Ordering::SeqCst) {
        return;
    }
    let Some(image) = appimage_path() else { return };
    // The window was just in use, so don't come back hidden in the tray.
    let args = std::env::args_os().skip(1).filter(|a| a != "--hidden" && a != "--tray");
    let mut cmd = std::process::Command::new(&image);
    cmd.args(args);
    // SAFETY: only an async-signal-safe syscall between fork and exec. It
    // stops descriptors we inherited without CLOEXEC (e.g. the old AppImage
    // runtime's keep-alive pipe) from leaking into the new instance; failure
    // (kernels < 5.11) is harmless.
    unsafe {
        cmd.pre_exec(|| {
            libc::close_range(3, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC as libc::c_int);
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(_) => log::info!("restarting {}", image.display()),
        Err(e) => log::error!("restarting {}: {e}", image.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test --release -- --ignored live_update_check --nocapture`
    /// Asks GitHub what this build would do. Build with
    /// `SOUNDPLAYER_COMMIT=<older sha>` to see the "new commits" path. To run
    /// the download and swap too, also set `APPIMAGE` to a throwaway file and
    /// `APPDIR` to a folder containing the test binary (`target/release/build`):
    /// the file then gets replaced by the release's AppImage.
    #[test]
    #[ignore]
    fn live_update_check() {
        let (notifier, _rx) = Notifier::new();
        let mut c = Checker::new(notifier);
        let status = c.try_check();
        println!("{status:?}  behind by {}: {:#?}", c.state.behind_by, c.state.commits);
        assert!(status.is_ok());
    }
}
