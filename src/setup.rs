// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Wires a project folder into Claude Code, and optionally starts the bridge at login.

use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const WATCH_TIMEOUT: u64 = 7 * 86_400 + 60;

fn exe() -> Result<String> {
    // Forward slashes work in the shells Claude Code uses on every platform.
    Ok(std::env::current_exe()?.to_string_lossy().replace('\\', "/"))
}

fn read_object(path: &Path) -> Result<Map<String, Value>> {
    match std::fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw)
            .with_context(|| format!("{} is not a JSON object; fix it before running setup", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e.into()),
    }
}

fn write_object(path: &Path, obj: &Map<String, Value>) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(obj)? + "\n")?;
    Ok(())
}

fn object<'a>(map: &'a mut Map<String, Value>, key: &str) -> Result<&'a mut Map<String, Value>> {
    map.entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("\"{key}\" is not an object"))
}

/// True for hook entries this program added, so setup can be re-run or undone.
fn ours(entry: &Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hooks| {
        hooks.iter().any(|h| {
            h["command"].as_str().is_some_and(|c| {
                c.rsplit('/').next().is_some_and(|f| f.starts_with("crosstalk")) && h["args"][0] == "hook"
            })
        })
    })
}

fn edit_hooks(settings: &mut Map<String, Value>, add: Option<&str>) -> Result<()> {
    let hooks = object(settings, "hooks")?;
    let events = ["SessionStart", "Stop", "UserPromptSubmit", "PreToolUse", "PostToolUse", "SessionEnd"];
    for event in events {
        let list = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("hooks.{event} is not a list"))?;
        list.retain(|e| !ours(e));
        if let Some(exe) = add {
            // `args` runs the program directly, so no shell quoting is involved.
            let run = |verb: &str| json!({ "type": "command", "command": exe, "args": ["hook", verb] });
            list.push(match event {
                "SessionStart" | "Stop" => {
                    let mut h = run("watch");
                    h["asyncRewake"] = json!(true);
                    h["timeout"] = json!(WATCH_TIMEOUT);
                    json!({ "hooks": [h] })
                }
                "UserPromptSubmit" => json!({ "hooks": [run("prompt")] }),
                "PreToolUse" => json!({ "matcher": "*", "hooks": [run("guard")] }),
                "PostToolUse" => json!({ "matcher": "*", "hooks": [run("check")] }),
                _ => json!({ "hooks": [run("end")] }),
            });
        }
    }
    hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    Ok(())
}

pub fn project(dir: &Path, remove: bool) -> Result<()> {
    let exe = exe()?;
    if !remove && !exe.rsplit('/').next().unwrap_or("").contains("crosstalk") {
        bail!("keep the program's file name as `crosstalk` so setup can recognise its own hooks");
    }
    let settings_path = dir.join(".claude").join("settings.local.json");
    let mcp_path = dir.join(".mcp.json");

    // Read and validate both files before changing either.
    let mut settings = read_object(&settings_path)?;
    let mut mcp = read_object(&mcp_path)?;

    edit_hooks(&mut settings, (!remove).then_some(exe.as_str()))?;
    if settings.get("hooks").and_then(Value::as_object).is_some_and(Map::is_empty) {
        settings.remove("hooks");
    }

    let permissions = object(&mut settings, "permissions")?;
    let allow = permissions.entry("allow").or_insert_with(|| json!([])).as_array_mut().context("permissions.allow is not a list")?;
    // Messaging runs without prompts so replies are automatic. File tools still ask.
    let quiet = crate::hook::MESSAGING.map(|t| format!("mcp__crosstalk__{t}"));
    allow.retain(|v| !v.as_str().is_some_and(|s| quiet.iter().any(|q| q == s)));
    if !remove {
        allow.extend(quiet.iter().map(|q| json!(q)));
    }

    let servers = object(&mut mcp, "mcpServers")?;
    if remove {
        servers.remove("crosstalk");
    } else {
        servers.insert("crosstalk".into(), json!({ "command": exe, "args": ["mcp"] }));
    }

    save(&settings_path, &settings, remove)?;
    save(&mcp_path, &mcp, remove)
}

/// Undoing setup deletes a file that has nothing left in it, and its folder if that is empty too.
fn save(path: &Path, config: &Map<String, Value>, remove: bool) -> Result<()> {
    fn hollow(v: &Value) -> bool {
        match v {
            Value::Object(o) => o.values().all(hollow),
            Value::Array(a) => a.is_empty(),
            _ => false,
        }
    }
    if !remove || !config.values().all(hollow) {
        return write_object(path, config);
    }
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    if let Some(dir) = path.parent().filter(|d| d.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))) {
        // Fails, as it should, when other files are in there.
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

/// Agents other than Claude Code get the MCP tools only: nothing here wakes
/// them, and no hook enforces the safeguard.
pub fn other(agent: &str, dir: &Path, remove: bool) -> Result<()> {
    let exe = exe()?;
    // Pins file sharing to this folder, wherever the agent starts the server.
    let project = std::path::absolute(dir)?.to_string_lossy().replace('\\', "/");
    let file = match agent {
        "cursor" => dir.join(".cursor").join("mcp.json"),
        "gemini" => dir.join(".gemini").join("settings.json"),
        "codex" => return codex(&user_home()?.join(".codex").join("config.toml"), &exe, &project, remove),
        _ => bail!("--ai can be {}", AGENTS.join(", ")),
    };
    let mut config = read_object(&file)?;
    let servers = object(&mut config, "mcpServers")?;
    if remove {
        servers.remove("crosstalk");
    } else {
        servers.insert("crosstalk".into(), json!({ "command": exe, "args": ["mcp"], "env": { "CLAUDE_PROJECT_DIR": project } }));
    }
    save(&file, &config, remove)
}

/// Codex keeps one TOML file per user. Only our own tables are rewritten.
fn codex(path: &Path, exe: &str, project: &str, remove: bool) -> Result<()> {
    let old = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut ours = false;
    let mut kept: String = old
        .lines()
        .filter(|line| {
            let line = line.trim();
            if line.starts_with('[') {
                ours = line == "[mcp_servers.crosstalk]" || line.starts_with("[mcp_servers.crosstalk.");
            }
            !ours
        })
        .map(|line| format!("{line}\n"))
        .collect();
    if !remove {
        // JSON string escaping is also valid in a TOML basic string.
        let q = |s: &str| serde_json::Value::from(s).to_string();
        kept = format!(
            "{}\n\n[mcp_servers.crosstalk]\ncommand = {}\nargs = [\"mcp\"]\n\n[mcp_servers.crosstalk.env]\nCLAUDE_PROJECT_DIR = {}\n",
            kept.trim_end(),
            q(exe),
            q(project)
        )
        .trim_start()
        .to_string();
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, kept)?;
    Ok(())
}

fn user_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("cannot find your home folder")
}

fn run(program: &str, args: &[&str]) -> Result<()> {
    let status = std::process::Command::new(program).args(args).status().with_context(|| format!("cannot run {program}"))?;
    if !status.success() {
        bail!("{program} failed with {status}");
    }
    Ok(())
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub const AGENTS: [&str; 4] = ["claude", "codex", "cursor", "gemini"];

pub fn is_home(dir: &Path) -> bool {
    match (user_home().and_then(|h| Ok(h.canonicalize()?)), dir.canonicalize()) {
        (Ok(home), Ok(dir)) => home == dir,
        _ => false,
    }
}

/// Folders that were set up, so they can be listed and undone.
fn folders_path() -> PathBuf {
    crate::common::home().join("folders.json")
}

pub fn folders() -> Vec<Value> {
    std::fs::read(folders_path()).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
}

pub fn remember(agent: &str, dir: &Path, remove: bool) -> Result<()> {
    let dir = std::path::absolute(dir)?.to_string_lossy().into_owned();
    let mut list = folders();
    // Codex has one entry for the whole computer, so a new folder replaces the last.
    list.retain(|f| f["agent"] != agent || (agent != "codex" && f["dir"] != dir.as_str()));
    if !remove {
        list.push(json!({ "agent": agent, "dir": dir }));
    }
    crate::common::write_private(&folders_path(), &serde_json::to_vec_pretty(&list)?)
}

/// Starts (or stops starting) the bridge at login.
pub fn autostart(enable: bool) -> Result<String> {
    let exe = exe()?;
    if cfg!(target_os = "macos") {
        // A second identity on this Mac must not replace the first one's login item.
        let label = match std::env::var("CROSSTALK_HOME") {
            Ok(h) => format!("uk.co.crosstalk.bridge.{}", &crate::common::sha256_hex(&h)[..8]),
            Err(_) => "uk.co.crosstalk.bridge".into(),
        };
        let path = user_home()?.join(format!("Library/LaunchAgents/{label}.plist"));
        let path_str = path.to_string_lossy().into_owned();
        if path.exists() {
            let _ = run("launchctl", &["unload", &path_str]);
        }
        if !enable {
            let _ = std::fs::remove_file(&path);
            return Ok("The bridge no longer starts at login.".into());
        }
        std::fs::create_dir_all(path.parent().context("no parent")?)?;
        let extra = std::env::var("CROSSTALK_HOME")
            .map(|h| format!("<key>EnvironmentVariables</key><dict><key>CROSSTALK_HOME</key><string>{}</string></dict>", xml(&h)))
            .unwrap_or_default();
        std::fs::write(
            &path,
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
                 <key>Label</key><string>{label}</string>\
                 <key>ProgramArguments</key><array><string>{}</string><string>daemon</string></array>\
                 <key>RunAtLoad</key><true/>\
                 <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>{extra}</dict></plist>\n",
                xml(&exe)
            ),
        )?;
        run("launchctl", &["load", &path_str])?;
    } else if cfg!(windows) {
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if !enable {
            run("reg", &["delete", key, "/v", "Crosstalk", "/f"])?;
            return Ok("The bridge no longer starts at login.".into());
        }
        // conhost --headless keeps a console window from appearing at login.
        let value = format!("conhost.exe --headless \"{}\" daemon", exe.replace('/', "\\"));
        run("reg", &["add", key, "/v", "Crosstalk", "/t", "REG_SZ", "/d", &value, "/f"])?;
    } else {
        let dir = user_home()?.join(".config/systemd/user");
        let unit = dir.join("crosstalk-bridge.service");
        if !enable {
            run("systemctl", &["--user", "disable", "--now", "crosstalk-bridge.service"])?;
            std::fs::remove_file(unit)?;
            return Ok("The bridge no longer starts at login.".into());
        }
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            &unit,
            format!("[Unit]\nDescription=Crosstalk bridge\n[Service]\nExecStart=\"{exe}\" daemon\nRestart=on-failure\n[Install]\nWantedBy=default.target\n"),
        )?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", "--now", "crosstalk-bridge.service"])?;
    }
    Ok("The bridge now starts at login.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_keeps_the_rest_of_the_file() {
        let path = std::env::temp_dir().join(format!("ct-codex-{}.toml", crate::common::random_hex(6)));
        let before = "model = \"x\"\n\n[mcp_servers.other]\ncommand = \"y\"\n";
        std::fs::write(&path, before).unwrap();
        codex(&path, "/bin/crosstalk", "/p one", false).unwrap();
        codex(&path, "/bin/crosstalk", "/p two", false).unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        assert_eq!(now.matches("[mcp_servers.crosstalk]").count(), 1);
        assert!(now.starts_with(before) && now.contains("\"/p two\"") && !now.contains("p one"));
        codex(&path, "/bin/crosstalk", "", true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim_end(), before.trim_end());
        std::fs::remove_file(path).unwrap();
    }
    use crate::common::random_hex;

    #[test]
    fn setup_keeps_other_settings_and_is_reversible() {
        let mut s: Map<String, Value> = serde_json::from_value(json!({
            "model": "opus",
            "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "mine.sh" }] }] }
        }))
        .unwrap();
        let before = s.clone();
        edit_hooks(&mut s, Some("/usr/local/bin/crosstalk")).unwrap();
        edit_hooks(&mut s, Some("/usr/local/bin/crosstalk")).unwrap();
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(s["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        edit_hooks(&mut s, None).unwrap();
        assert_eq!(s, before);
    }

    #[test]
    fn removing_from_a_folder_leaves_nothing_of_ours() {
        let dir = std::env::temp_dir().join(format!("ct-setup-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        // The test binary is named crosstalk-<hash>, so setup accepts it.
        project(&dir, false).unwrap();
        assert!(dir.join(".mcp.json").exists());
        project(&dir, true).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // Someone else's settings stay, and so does the folder holding them.
        std::fs::create_dir(dir.join(".claude")).unwrap();
        std::fs::write(dir.join(".claude/settings.local.json"), r#"{"model":"opus"}"#).unwrap();
        project(&dir, false).unwrap();
        project(&dir, true).unwrap();
        let left = std::fs::read_to_string(dir.join(".claude/settings.local.json")).unwrap();
        assert!(left.contains("opus") && !left.contains("crosstalk"), "{left}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
