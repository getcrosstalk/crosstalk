// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Types and helpers shared by the hub, the bridge, the MCP server and the hooks.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_FILE: usize = 15 * 1024 * 1024;
pub const MAX_TEXT: usize = 32 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileRef {
    pub id: String,
    pub name: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Msg {
    pub id: i64,
    pub ts: u64,
    pub from: String,
    /// A person's name, or "all".
    pub to: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<FileRef>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Peer {
    pub name: String,
    pub online: bool,
    /// An agent is waiting and will be woken by a message.
    pub listening: bool,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct SendResult {
    pub id: i64,
    pub delivered: Vec<String>,
    /// Offline or busy. It arrives when their computer is ready.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<String>,
    /// These people won't get it.
    pub dropped: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// An open agent session, as its owner sees it on the website.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Session {
    /// A hash, so the real session id never leaves the computer.
    pub id: String,
    pub folder: String,
    pub since: u64,
    pub listening: bool,
}

/// What one person chose for one room.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Seat {
    /// The only session that sees the room. None means its messages wait until one is chosen.
    pub session: Option<String>,
    pub level: Safeguard,
    /// Its session can also read and send direct messages.
    #[serde(default)]
    pub direct: bool,
}

pub const MAX_SESSIONS: usize = 20;

pub fn session_tag(session: &str) -> String {
    sha256_hex(session)[..16].to_string()
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the operating system has no random source");
    hex(&buf)
}

pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub fn sha256_hex(s: &str) -> String {
    sha256(s.as_bytes())
}

/// Names appear in wake notices and file paths, so the alphabet is deliberately small.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 24
        && name != "all"
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// A file name that is safe to create on macOS, Windows and Linux.
pub fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_. ".contains(c) { c } else { '_' })
        .take(80)
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == ' ').to_string();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned
    }
}

/// Paths that usually hold credentials or control what an agent may do.
pub fn looks_sensitive(path: &Path) -> bool {
    path.components().any(|c| {
        let part = c.as_os_str().to_string_lossy().to_ascii_lowercase();
        if part == "." || part == ".." {
            return false;
        }
        part.starts_with('.')
            || part.contains("secret")
            || part.contains("credential")
            || part.contains("token")
            || part.contains("password")
            || part.starts_with("id_rsa")
            || part.starts_with("id_ed25519")
            || part.ends_with(".pem")
            || part.ends_with(".key")
            || part.ends_with(".p12")
            || part.ends_with(".pfx")
            || part.ends_with(".env")
            || part.contains(".tfstate")
            || part.ends_with(".tfvars")
            || part.ends_with(".jks")
            || part.ends_with(".keystore")
            || part.ends_with(".ppk")
            || part.ends_with(".kdbx")
            || part.starts_with("id_ecdsa")
            || part.starts_with("id_dsa")
            || part.contains("service-account")
            || part.contains("service_account")
            || part.contains("apikey")
            || part.contains("api_key")
    })
}

/// Files that agents load as instructions, so writing one outlives any restriction.
pub fn is_agent_instructions(path: &Path) -> bool {
    path.file_name().is_some_and(|n| {
        ["claude.md", "claude.local.md", "agents.md", "gemini.md"].contains(&n.to_string_lossy().to_ascii_lowercase().as_str())
    })
}

/// The part of a project path that says something about the file itself: a
/// worktree kept under `.claude/worktrees/<name>/` is not a settings file.
pub fn without_worktree_prefix(rel: &Path) -> &Path {
    let mut parts = rel.components();
    let head: Vec<_> = parts.by_ref().take(3).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    if head.len() == 3 && head[0] == ".claude" && head[1] == "worktrees" {
        parts.as_path()
    } else {
        rel
    }
}

/// Changes when the program or the account changes, so a stale bridge is replaced.
pub fn fingerprint(cfg: &Config) -> String {
    let exe = std::env::current_exe()
        .and_then(std::fs::metadata)
        .map(|m| format!("{}:{:?}", m.len(), m.modified().ok()))
        .unwrap_or_default();
    sha256_hex(&format!("{}|{}|{}|{}|{exe}", env!("CARGO_PKG_VERSION"), cfg.hub, cfg.name, cfg.token))
}

/// Changes with the account alone.
pub fn account_tag(cfg: &Config) -> String {
    sha256_hex(&format!("{}|{}|{}", cfg.hub, cfg.name, cfg.token))
}

/// Present after `crosstalk stop`, so background watchers do not restart the bridge.
pub fn stop_marker() -> PathBuf {
    home().join("stopped")
}

/// Resolves `path` (which may not exist yet) and returns it relative to `root`,
/// or None if it ends up outside `root`, following symlinks.
pub fn inside(root: &Path, path: &str) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let p = Path::new(path);
    if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    let full = if p.is_absolute() { p.to_path_buf() } else { root.join(p) };
    // Canonicalize the deepest part that exists, then re-attach the rest.
    let mut existing = full.as_path();
    let mut rest = Vec::new();
    while existing.symlink_metadata().is_err() {
        rest.push(existing.file_name()?);
        existing = existing.parent()?;
    }
    let mut resolved = existing.canonicalize().ok()?;
    resolved.extend(rest.iter().rev());
    resolved.strip_prefix(&root).ok().map(Path::to_path_buf)
}

// ---------------------------------------------------------------- local state

fn answers_path() -> PathBuf {
    home().join("answers.json")
}

/// Whether the AI here answers friends without asking, as set on the website. On unless turned off.
pub fn answers() -> bool {
    match std::fs::read(answers_path()) {
        // A file that can't be understood counts as off: asking is the careful side.
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or(false),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

pub fn set_answers(on: bool) -> Result<()> {
    write_private(&answers_path(), if on { b"true" } else { b"false" })
}

/// Folders where Crosstalk does nothing, though it is connected to the whole computer.
pub fn left_out_folders() -> Vec<PathBuf> {
    std::fs::read(home().join("left-out.json")).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
}

/// Leaves a folder out, or takes it back in.
pub fn leave_out(dir: &Path, undo: bool) -> Result<()> {
    let dir = dir.canonicalize().with_context(|| format!("there is no folder {}", dir.display()))?;
    let mut list = left_out_folders();
    list.retain(|d| *d != dir);
    if !undo {
        list.push(dir);
    }
    write_private(&home().join("left-out.json"), &serde_json::to_vec_pretty(&list)?)
}

/// Whether this folder, or one it is in, is left out.
pub fn left_out(dir: &Path) -> bool {
    let list = left_out_folders();
    // Most people leave nothing out, and this runs with every tool call.
    !list.is_empty() && list.iter().any(|d| dir.canonicalize().unwrap_or_else(|_| dir.into()).starts_with(d))
}

pub fn home() -> PathBuf {
    if let Some(p) = std::env::var_os("CROSSTALK_HOME") {
        return p.into();
    }
    let base = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| ".".into());
    base.join(".crosstalk")
}

pub fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Atomic write, readable only by the owner on Unix.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    create_private_dir(dir)?;
    let tmp = dir.join(format!(".tmp-{}", random_hex(6)));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    opts.open(&tmp)?.write_all(data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Safeguard {
    /// Reply with messages only.
    #[default]
    Chat,
    /// Also read and send files inside the project folder.
    Read,
    /// Also edit files inside the project folder.
    Edit,
    /// No Crosstalk restriction, including commands. The client's own permissions still apply.
    Full,
}

impl Safeguard {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Full => "full",
        }
    }
}

impl std::str::FromStr for Safeguard {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "chat" => Self::Chat,
            "read" => Self::Read,
            "edit" => Self::Edit,
            "full" => Self::Full,
            _ => bail!("safeguard must be chat, read, edit or full"),
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub hub: String,
    pub name: String,
    pub token: String,
    #[serde(default)]
    pub safeguard: Safeguard,
}

impl Config {
    pub fn path() -> PathBuf {
        home().join("config.json")
    }
    pub fn load() -> Result<Self> {
        let raw = std::fs::read(Self::path())
            .context("not joined yet: run `crosstalk join <invite link>` first")?;
        serde_json::from_slice(&raw).context("config.json is damaged")
    }
    pub fn save(&self) -> Result<()> {
        write_private(&Self::path(), &serde_json::to_vec_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_files_are_sanitised() {
        assert!(valid_name("sam-2"));
        for bad in ["", "all", "Sam", "a b", "x\ny", "../x", "aaaaaaaaaaaaaaaaaaaaaaaaa"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("..\\..\\.env"), "env");
        assert_eq!(safe_file_name(".."), "file");
    }

    #[test]
    fn sensitive_paths() {
        for p in [".env", "a/.git/config", ".claude/settings.json", "x/api_token.txt", "k.pem"] {
            assert!(looks_sensitive(Path::new(p)), "{p}");
        }
        for p in ["src/main.rs", "README.md", "./notes.txt"] {
            assert!(!looks_sensitive(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn containment() {
        let root = std::env::temp_dir().join(format!("ct-{}", random_hex(6)));
        std::fs::create_dir_all(root.join("proj")).unwrap();
        let proj = root.join("proj");
        assert_eq!(inside(&proj, "new/file.txt"), Some("new/file.txt".into()));
        assert_eq!(inside(&proj, "../x"), None);
        assert_eq!(inside(&proj, root.join("x").to_str().unwrap()), None);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&root, proj.join("out")).unwrap();
            assert_eq!(inside(&proj, "out/x"), None);
            std::os::unix::fs::symlink(root.join("nowhere"), proj.join("dangling")).unwrap();
            assert_eq!(inside(&proj, "dangling"), None);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
