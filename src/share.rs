// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! What the developer tools send: changes in a project, the names in an environment file, and what
//! answers on a port of this computer.

use crate::common::*;
use anyhow::{bail, ensure, Context, Result};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MOST_FILES: usize = 400;

/// Changes git knows about, without files that hold secrets. The second part says what was left out.
pub async fn git_diff(project: &Path, since: Option<&str>, staged: bool, paths: &[&str]) -> Result<(String, String)> {
    let since = since.unwrap_or("HEAD");
    let plain = |c: char| c.is_ascii_alphanumeric() || "./_-~^@{}".contains(c);
    ensure!(!since.starts_with('-') && !since.is_empty() && since.chars().all(plain), "`since` is a branch, tag or commit");
    for p in paths {
        ensure!(inside(project, p).is_some(), "{p} is not inside this project");
    }
    let run = |names: bool, files: Vec<String>| async move {
        let mut cmd = tokio::process::Command::new("git");
        // Nothing the project's own settings name is run.
        cmd.current_dir(project).args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "-c", "core.quotepath=false"]);
        cmd.args(["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--no-renames", "--relative"]);
        if staged {
            cmd.arg("--cached");
        }
        if names {
            cmd.args(["--name-only", "-z"]);
        }
        cmd.args([since, "--"]).args(files).stdin(std::process::Stdio::null()).kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(20), cmd.output()).await.context("git took too long")?.context("cannot run git")?;
        ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("git gave no reason"));
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let names = run(true, paths.iter().map(|p| p.to_string()).collect()).await?;
    let (held, kept): (Vec<String>, Vec<String>) = names.split('\0').filter(|n| !n.is_empty()).map(str::to_string).partition(|n| looks_sensitive(Path::new(n)));
    let left_out = match held.len() {
        0 => String::new(),
        _ => format!("Left out, because they look like secrets or settings: {}.", held.join(", ")),
    };
    ensure!(!kept.is_empty(), "there are no changes to send. New files count once git tracks them. {left_out}");
    ensure!(kept.len() <= MOST_FILES, "{} files changed, which is too many for one message; choose some with `paths`", kept.len());
    let diff = run(false, kept).await?;
    if let Some(place) = secret_in(&diff) {
        bail!("not sent: {place} looks like a password or key. Leave that file out with `paths`, or ask your user");
    }
    Ok((diff, left_out))
}

/// The file and line of the first thing in a diff that looks like a password or key. Never what it is.
fn secret_in(diff: &str) -> Option<String> {
    let (mut file, mut line, mut body) = ("the diff", 0, false);
    for text in diff.lines() {
        if text.starts_with("diff --git ") {
            body = false;
        }
        if !body {
            // A file that was deleted has no name after +++.
            if let Some(name) = text.strip_prefix("+++ b/").or(text.strip_prefix("--- a/")) {
                file = name;
            }
        }
        if let Some(at) = text.strip_prefix("@@ -").and_then(|t| t.split('+').nth(1)) {
            body = true;
            line = at.split([',', ' ']).next().and_then(|n| n.parse::<usize>().ok()).unwrap_or(1);
            // What git repeats after the second @@ is a line of the file too.
            if looks_secret(at) {
                return Some(format!("{file}, near line {line}"));
            }
            continue;
        }
        if body && looks_secret(text) {
            return Some(format!("{file}, near line {line}"));
        }
        if body && !text.starts_with('-') {
            line += 1;
        }
    }
    None
}

fn looks_secret(line: &str) -> bool {
    // What git puts in front of each line.
    let line = line.strip_prefix(['+', '-', ' ']).unwrap_or(line);
    if line.contains("PRIVATE KEY-----") {
        return true;
    }
    let word = |c: char| c.is_ascii_alphanumeric() || "_-.+/=".contains(c);
    let starts = [
        ("ghp_", 30), ("gho_", 30), ("ghu_", 30), ("ghs_", 30), ("ghr_", 30), ("github_pat_", 30), ("glpat-", 20), ("sk-", 24), ("sk_live_", 20),
        ("rk_live_", 20), ("whsec_", 20), ("xoxb-", 20), ("xoxp-", 20), ("xoxa-", 20), ("xapp-", 20), ("AIza", 35), ("ya29.", 30), ("npm_", 30), ("hf_", 30),
        ("SG.", 40), ("AKIA", 20), ("ASIA", 20), ("dop_v1_", 40), ("pypi-", 40),
    ];
    for w in line.split(|c| !word(c)) {
        // The value of `key=value` on its own, as well as the whole.
        for w in [w, w.split_once('=').map_or("", |(_, v)| v)] {
            if starts.iter().any(|(s, n)| w.starts_with(s) && w.len() >= *n) || (w.starts_with("eyJ") && w.len() > 60 && w.matches('.').count() == 2) {
                return true;
            }
        }
    }
    // An address with a password in it.
    if let Some((who, _)) = line.split_once("://").and_then(|(_, rest)| rest.split(['/', ' ', '"', '\'']).next()?.split_once('@')) {
        if who.split_once(':').is_some_and(|(_, p)| !p.is_empty() && !p.starts_with(['$', '{', '<', '%'])) {
            return true;
        }
    }
    // password = "…", and the like.
    let Some(at) = line.find(['=', ':']) else { return false };
    let (name, value) = (line[..at].to_ascii_lowercase(), line[at + 1..].trim_start_matches(['=', ':', '>', ' ']));
    let named = ["password", "passwd", "secret", "token", "api_key", "apikey", "api-key", "private_key", "access_key"].iter().any(|n| name.contains(n));
    let value = value.strip_prefix(['"', '\'', '`']).map_or(value.trim_end_matches([',', ';']), |v| v.split(['"', '\'', '`']).next().unwrap_or(""));
    named
        && value.len() >= 12
        && value.chars().all(|c| c.is_ascii_graphic() && !"(){}[]<>$".contains(c))
        && value.chars().any(|c| c.is_ascii_digit())
        && value.chars().any(|c| c.is_ascii_alphabetic())
}

/// The names in an environment file, never what they are set to, nor its comments.
pub fn env_template(project: &Path, path: &str) -> Result<String> {
    let rel = inside(project, path).with_context(|| format!("{path} is not inside this project"))?;
    let name = rel.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    ensure!(name.starts_with(".env") || name.ends_with(".env"), "this only reads environment files, such as .env");
    let text = std::fs::read_to_string(project.canonicalize()?.join(rel)).with_context(|| format!("cannot read {path}"))?;
    let names = env_names(&text)?;
    ensure!(!names.is_empty(), "{path} sets no variables");
    Ok(names.iter().map(|n| format!("{n}=\n")).collect())
}

fn env_names(text: &str) -> Result<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    // Values can run over several lines, and those lines must not pass for names.
    let mut open: Option<char> = None;
    let mut key = false;
    let ends = |rest: &str, quote: char| {
        let mut before = ' ';
        rest.chars().any(|c| c == quote && std::mem::replace(&mut before, c) != '\\' || { before = c; false })
    };
    for line in text.lines() {
        if let Some(quote) = open {
            if ends(line, quote) {
                open = None;
            }
            continue;
        }
        if key {
            key = !line.contains("-----END");
            continue;
        }
        let line = line.trim_start();
        let line = line.strip_prefix("export ").unwrap_or(line);
        key = !line.starts_with('#') && line.contains("-----BEGIN") && !line.contains("-----END");
        let Some((name, value)) = line.split_once('=') else { continue };
        let name = name.trim();
        if line.starts_with('#') || name.is_empty() || name.len() > 60 || name.starts_with(|c: char| c.is_ascii_digit()) || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let value = value.trim_start();
        if let Some(quote) = value.chars().next().filter(|c| "\"'`".contains(*c)) {
            open = (!ends(&value[1..], quote)).then_some(quote);
            key &= open.is_none();
            // The quotes say where it ends.
            if open.is_some() || value.contains("-----BEGIN") {
                key = false;
            }
        }
        if !names.iter().any(|n| n == name) {
            names.push(name.into());
        }
    }
    ensure!(open.is_none() && !key, "a value in that file never ends, so its names can't be told apart from its values");
    Ok(names)
}

/// What answers on these ports of this computer. Only that it does and what kind of thing it is, not what it says.
pub async fn ports(ports: &[u16]) -> Result<String> {
    ensure!(!ports.is_empty() && ports.len() <= 10, "give 1 to 10 port numbers");
    let mut out = String::new();
    for port in ports {
        out += &format!("- Port {port}: {}\n", port_state(*port).await);
    }
    Ok(out + "These are on my computer only. Nobody else can open them unless I share them some other way.")
}

async fn port_state(port: u16) -> String {
    let quick = Duration::from_secs(2);
    let mut found = None;
    for host in ["127.0.0.1", "::1"] {
        if let Ok(Ok(s)) = tokio::time::timeout(quick, tokio::net::TcpStream::connect((host, port))).await {
            found = Some(s);
            break;
        }
    }
    let Some(mut s) = found else { return "nothing is running".into() };
    let mut head = Vec::new();
    let _ = tokio::time::timeout(quick, async {
        s.write_all(format!("GET / HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
        let mut part = [0; 2048];
        while head.len() < 16_384 && !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut part).await? {
                0 => break,
                n => head.extend_from_slice(&part[..n]),
            }
        }
        std::io::Result::Ok(())
    })
    .await;
    let head = String::from_utf8_lossy(&head);
    let status = head.strip_prefix("HTTP/1.").and_then(|h| h.get(2..5)).and_then(|s| s.parse::<u16>().ok());
    let Some(status) = status else { return "something is running, but it isn't a website or web API".into() };
    let kind = head.lines().take_while(|l| !l.is_empty()).find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.split(';').next().unwrap_or("").trim().to_string()));
    let kind: String = kind.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || "/.+-".contains(*c)).take(60).collect();
    match kind.is_empty() {
        true => format!("a web server answers with status {status}"),
        false => format!("a web server answers with status {status} and {kind}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_leave_an_environment_file() {
        let text = "# OLD=1\nexport A=one\nB = \"two # x\"\nC='multi\nHIDDEN=yes\nend'\nD=\nA=again\nE=\"a\\\"\nALSO=hidden\"\nKEY=-----BEGIN PRIVATE KEY-----\nabcDEF=\n-----END PRIVATE KEY-----\nbad-name=1\nF=\"-----BEGIN X-----\nzzz=\n-----END X-----\"\nLAST=1\n";
        assert_eq!(env_names(text).unwrap(), ["A", "B", "C", "D", "E", "KEY", "F", "LAST"]);
        assert!(env_names("A=\"never closed\nB=2").is_err());
    }

    #[test]
    fn secrets_in_changes_are_noticed() {
        // Put together here, so no scanner takes this file for a leak.
        let token = format!("ghp_{}", "a1".repeat(18));
        for bad in [
            format!("+let t = \"{token}\";"),
            format!("+TOKEN={token}"),
            format!("+-----BEGIN RSA {} KEY-----", "PRIVATE"),
            "+url = postgres://app:hunter2@db/x".into(),
            "+  password: 'correct-horse-9'".into(),
            "+API_KEY=abcdef123456789".into(),
        ] {
            assert!(looks_secret(&bad), "{bad}");
        }
        for fine in ["+let password = read_password(prompt1);", "+token: String,", "+see https://example.com/a?b=c", "+password = \"\"", "+postgres://app:$PASSWORD@db", "+let next_token = tokens[index1];"] {
            assert!(!looks_secret(fine), "{fine}");
        }
        let diff = format!("diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +7,3 @@\n fine\n+{token}\n");
        assert_eq!(secret_in(&diff).unwrap(), "x.rs, near line 8");
    }
}
