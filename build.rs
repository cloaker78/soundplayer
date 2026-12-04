//! Stamps the binary with the git commit it was built from
//! (`SOUNDPLAYER_COMMIT`, a full SHA or ""), which the updater compares with
//! the latest GitHub release. CI sets the variable itself; local builds read
//! `.git` directly, so no `git` binary is needed and a source tarball just
//! yields "".

use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=SOUNDPLAYER_COMMIT");
    let commit = std::env::var("SOUNDPLAYER_COMMIT")
        .ok()
        .and_then(|s| full_sha(&s))
        .or_else(|| git_head(&PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())))
        .unwrap_or_default();
    println!("cargo:rustc-env=SOUNDPLAYER_COMMIT={commit}");
}

fn full_sha(s: &str) -> Option<String> {
    let s = s.trim();
    (s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

/// Rebuild when `path` changes; for a file that doesn't exist yet, watch its
/// folder instead (Cargo would otherwise rerun the script on every build).
fn watch(path: &Path) {
    let p = if path.exists() { path } else { path.parent().unwrap_or(path) };
    println!("cargo:rerun-if-changed={}", p.display());
}

fn git_head(manifest_dir: &Path) -> Option<String> {
    let dot_git = manifest_dir.join(".git");
    // A worktree or submodule has a `.git` file pointing at the real directory.
    let git = if dot_git.is_dir() {
        dot_git
    } else {
        let text = fs::read_to_string(&dot_git).ok()?;
        manifest_dir.join(text.strip_prefix("gitdir:")?.trim())
    };
    let head_file = git.join("HEAD");
    watch(&head_file);
    let head = fs::read_to_string(&head_file).ok()?;
    let Some(name) = head.trim().strip_prefix("ref:").map(str::trim) else {
        return full_sha(&head); // detached HEAD
    };
    // Worktrees keep branch refs in the shared ("common") directory.
    let common = fs::read_to_string(git.join("commondir")).map(|c| git.join(c.trim())).unwrap_or(git);
    let loose = common.join(name);
    let packed = common.join("packed-refs");
    watch(&loose);
    watch(&packed);
    if let Ok(sha) = fs::read_to_string(&loose) {
        return full_sha(&sha);
    }
    fs::read_to_string(&packed)
        .ok()?
        .lines()
        .find_map(|l| l.split_once(' ').filter(|(_, n)| *n == name).and_then(|(sha, _)| full_sha(sha)))
}
