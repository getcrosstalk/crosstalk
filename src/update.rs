// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Keeps the downloaded program up to date.
//!
//! A release is a list of checksums signed with a key that is never on the server, so whoever runs a server, or
//! breaks into one, can hold an update back but can't make anyone install something else. Older versions are refused.

use crate::common::*;
use anyhow::{bail, ensure, Context, Result};
use ed25519_dalek::{Signature, VerifyingKey};
use std::path::{Path, PathBuf};
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_DOWNLOAD: usize = 100 * 1024 * 1024;
pub const LIST: &str = "RELEASE";
pub const SIGNATURE: &str = "RELEASE.sig";

/// Only numbers and dots, so a version can be shown and compared safely.
pub fn parse(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<u32> = version.split('.').map(|p| p.parse().ok().filter(|_| p.len() < 6 && !p.starts_with('+'))).collect::<Option<_>>()?;
    parts.try_into().ok()
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.trim();
    if s.len() != N * 2 || !s.is_ascii() {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..N).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect();
    bytes?.try_into().ok()
}

fn keys() -> Vec<VerifyingKey> {
    // Only the tests can bring their own key.
    #[cfg(debug_assertions)]
    if let Ok(key) = std::env::var("CROSSTALK_RELEASE_KEY") {
        return read_keys(&key);
    }
    read_keys(include_str!("release.pub"))
}

fn read_keys(list: &str) -> Vec<VerifyingKey> {
    list.lines().filter_map(unhex).filter_map(|k| VerifyingKey::from_bytes(&k).ok()).collect()
}

fn testing() -> bool {
    cfg!(debug_assertions) && std::env::var_os("CROSSTALK_RELEASE_KEY").is_some()
}

/// Why this copy never updates itself, if it doesn't. The downloads are built without a server in them.
pub fn cannot() -> Option<&'static str> {
    if testing() {
        None
    } else if cfg!(feature = "hub") || download().is_none() {
        Some("this copy was built from source; update the source and build it again")
    } else if keys().is_empty() {
        Some("this version can't check for updates; install the latest from the website")
    } else {
        None
    }
}

fn setting() -> PathBuf {
    home().join("updates.json")
}

pub fn wanted() -> bool {
    match std::fs::read(setting()) {
        // A file that can't be understood counts as off.
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or(false),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

pub fn set(on: bool) -> Result<()> {
    write_private(&setting(), if on { b"true" } else { b"false" })
}

/// Whether this copy updates by itself.
pub fn on() -> bool {
    cannot().is_none() && wanted()
}

/// How long the bridge waits before it looks again. Spread out, so computers don't all ask at once.
pub fn pause(first: bool) -> Duration {
    let some = u64::from_str_radix(&random_hex(2), 16).unwrap_or(0);
    match first {
        _ if testing() => Duration::from_millis(500),
        true => Duration::from_secs(60 + some % 120),
        false => Duration::from_secs(5 * 3600 + some % 7200),
    }
}

fn download() -> Option<&'static str> {
    if cfg!(windows) {
        Some("crosstalk.exe")
    } else if cfg!(target_os = "macos") || testing() {
        Some("crosstalk-mac.tar.gz")
    } else {
        None
    }
}

struct Release {
    version: String,
    files: Vec<(String, String)>,
}

/// The first line names the version, the others are checksums, as `shasum` writes them.
fn read(list: &[u8], signature: &str, keys: &[VerifyingKey]) -> Result<Release> {
    let signature = Signature::from_bytes(&unhex(signature).context("the update's signature is damaged")?);
    ensure!(keys.iter().any(|k| k.verify_strict(list, &signature).is_ok()), "the update is not signed by Crosstalk");
    let text = std::str::from_utf8(list)?;
    let version = text.lines().next().and_then(|l| l.strip_prefix("crosstalk ")).filter(|v| parse(v).is_some()).context("the update names no version")?;
    let files = text.lines().skip(1).filter_map(|l| l.split_once("  ")).map(|(sum, name)| (name.to_string(), sum.to_string())).collect();
    Ok(Release { version: version.into(), files })
}

async fn get(http: &reqwest::Client, url: String, max: usize) -> Result<Option<Vec<u8>>> {
    let mut res = http.get(url).send().await?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    ensure!(res.status().is_success(), "the server returned {}", res.status());
    let mut data = Vec::new();
    while let Some(part) = res.chunk().await? {
        ensure!(data.len() + part.len() <= max, "the download is too large");
        data.extend_from_slice(&part);
    }
    Ok(Some(data))
}

/// A newer version, checked and lying next to the program it replaces. Removed again unless it is put in place.
pub struct Ready {
    pub version: String,
    new: PathBuf,
    exe: PathBuf,
}

impl Drop for Ready {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.new);
    }
}

/// Looks for a newer version and downloads it. None if this is the latest, or the server offers no signed one.
pub async fn fetch(http: &reqwest::Client, hub: &str) -> Result<Option<Ready>> {
    let from = format!("{hub}/download");
    // The time keeps any cache on the way from answering with an older list.
    let Some(list) = get(http, format!("{from}/{LIST}?{}", now()), 64 * 1024).await? else { return Ok(None) };
    let signature = get(http, format!("{from}/{SIGNATURE}?{}", now()), 1024).await?.context("the update is not signed")?;
    let release = read(&list, std::str::from_utf8(&signature)?, &keys())?;
    if parse(&release.version) <= parse(VERSION) {
        return Ok(None);
    }
    let name = download().context("there is no download for this system")?;
    let sum = &release.files.iter().find(|(n, _)| n == name).context("the update has no download for this system")?.1;
    let data = get(http, format!("{from}/{name}?{sum}"), MAX_DOWNLOAD).await?.context("the update is missing its download")?;
    ensure!(sha256(&data) == *sum, "the download does not match its checksum");
    let program = if name.ends_with(".gz") { unpack(&data)? } else { data };

    // Projects remember the program's path, so it is replaced where it is.
    let exe = std::env::current_exe()?.canonicalize()?;
    let new = exe.with_file_name(format!("crosstalk.new-{}{}", random_hex(4), std::env::consts::EXE_SUFFIX));
    let ready = Ready { version: release.version, new, exe };
    write_program(&ready.new, &program).with_context(|| format!("cannot write next to {}", ready.exe.display()))?;
    // One that doesn't start on this computer must never replace one that does.
    let said = tokio::time::timeout(Duration::from_secs(60), tokio::process::Command::new(&ready.new).arg("--version").kill_on_drop(true).output()).await??;
    ensure!(String::from_utf8_lossy(&said.stdout).trim() == format!("crosstalk {}", ready.version), "the new version does not start on this computer");
    Ok(Some(ready))
}

fn write_program(path: &Path, data: &[u8]) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o755);
    }
    let mut file = opts.open(path)?;
    std::io::Write::write_all(&mut file, data)?;
    file.sync_all()?;
    Ok(())
}

fn unpack(archive: &[u8]) -> Result<Vec<u8>> {
    let path = home().join(format!("update-{}.tar.gz", random_hex(4)));
    write_private(&path, archive)?;
    let out = std::process::Command::new("tar").arg("-xzOf").arg(&path).arg("crosstalk").output();
    let _ = std::fs::remove_file(&path);
    let out = out?;
    ensure!(out.status.success() && !out.stdout.is_empty(), "the download could not be unpacked");
    Ok(out.stdout)
}

impl Ready {
    /// Replaces the program. Chats that are open keep running the one they started with.
    pub fn install(self) -> Result<PathBuf> {
        swap(&self.new, &self.exe)?;
        Ok(self.exe.clone())
    }
}

fn swap(new: &Path, exe: &Path) -> Result<()> {
    if !cfg!(windows) {
        return Ok(std::fs::rename(new, exe)?);
    }
    // Windows will not replace a running program, but it will rename one.
    tidy(exe);
    let old = exe.with_file_name(format!("crosstalk.old-{}", random_hex(4)));
    std::fs::rename(exe, &old)?;
    if let Err(e) = std::fs::rename(new, exe) {
        std::fs::rename(&old, exe).context("the program could not be put back; install it again from the website")?;
        bail!(e);
    }
    Ok(())
}

/// Removes programs that were replaced earlier. Windows keeps those that are still running.
fn tidy(exe: &Path) {
    let files = exe.parent().and_then(|d| std::fs::read_dir(d).ok());
    for f in files.into_iter().flatten().flatten() {
        if f.file_name().to_string_lossy().starts_with("crosstalk.old") {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

/// `crosstalk release`, for whoever publishes Crosstalk. deploy/release.sh runs it.
#[cfg(feature = "hub")]
pub mod publish {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// The private key, then the public one.
    pub fn new_key() -> (String, String) {
        let secret = random_hex(32);
        let public = SigningKey::from_bytes(&unhex(&secret).expect("just made")).verifying_key();
        (secret, hex(public.as_bytes()))
    }

    /// Writes the signed list of what is in a folder of downloads.
    pub fn sign(dir: &Path, version: &str, secret: &str) -> Result<()> {
        ensure!(parse(version).is_some(), "a version looks like 1.2.3");
        let key = SigningKey::from_bytes(&unhex(secret).context("that is not a release key")?);
        let mut list = format!("crosstalk {version}\n");
        for name in ["crosstalk-mac.tar.gz", "crosstalk.exe"] {
            let data = std::fs::read(dir.join(name)).with_context(|| format!("no {name} in {}", dir.display()))?;
            list += &format!("{}  {name}\n", sha256(&data));
        }
        let signature = hex(&key.sign(list.as_bytes()).to_bytes());
        read(list.as_bytes(), &signature, &keys()).context("programs with this source's src/release.pub would refuse this key")?;
        std::fs::write(dir.join(LIST), list)?;
        std::fs::write(dir.join(SIGNATURE), signature + "\n")?;
        Ok(())
    }
}

#[cfg(all(test, feature = "hub"))]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn versions_compare_by_number() {
        assert!(parse("0.10.0") > parse("0.9.9"));
        for bad in ["", "1", "1.2", "1.2.3.4", "1.2.x", "1.2.-3", "1.2.+3", "1.2.3\n", " 1.2.3", "1.2.9999999"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
        assert!(parse(VERSION).is_some());
    }

    #[test]
    fn only_a_signed_list_is_believed() {
        let (ours, theirs) = (SigningKey::from_bytes(&[7; 32]), SigningKey::from_bytes(&[8; 32]));
        let keys = read_keys(&format!("# a note\n{}\n\n", hex(ours.verifying_key().as_bytes())));
        let list = b"crosstalk 1.2.3\nabcd  crosstalk.exe\n";
        let sign = |k: &SigningKey, l: &[u8]| hex(&k.sign(l).to_bytes());
        let good = read(list, &(sign(&ours, list) + "\n"), &keys).unwrap();
        assert_eq!((good.version.as_str(), good.files), ("1.2.3", vec![("crosstalk.exe".into(), "abcd".into())]));
        assert!(read(list, &sign(&theirs, list), &keys).is_err());
        assert!(read(b"crosstalk 1.2.4\nabcd  crosstalk.exe\n", &sign(&ours, list), &keys).is_err());
        assert!(read(list, &sign(&ours, list), &[]).is_err(), "no key means no updates");
        assert!(read(list, "", &keys).is_err());
        // Something else signed with the key isn't a release.
        assert!(read(b"hello", &sign(&ours, b"hello"), &keys).is_err());
    }

    #[test]
    fn a_running_program_can_be_replaced() {
        let dir = std::env::temp_dir().join(format!("ct-swap-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let (exe, new) = (dir.join("crosstalk.exe"), dir.join("crosstalk.new-1.exe"));
        let (program, args): (PathBuf, &[&str]) = match std::env::var_os("SystemRoot") {
            Some(root) => (Path::new(&root).join("System32").join("ping.exe"), &["-n", "20", "127.0.0.1"]),
            None => ("/bin/sleep".into(), &["20"]),
        };
        std::fs::copy(program, &exe).unwrap();
        for round in ["one", "two"] {
            let child = std::process::Command::new(&exe).args(args).stdout(std::process::Stdio::null()).spawn();
            std::fs::write(&new, round).unwrap();
            swap(&new, &exe).unwrap();
            assert_eq!((std::fs::read_to_string(&exe).unwrap().as_str(), new.exists()), (round, false));
            // The second time there is nothing that runs, only text.
            if let Ok(mut child) = child {
                child.kill().unwrap();
                child.wait().unwrap();
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
