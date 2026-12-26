// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Connects AI tools, for one folder or the whole computer, and starts the bridge at login.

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
    write_whole(path, &(serde_json::to_string_pretty(obj)? + "\n"))
}

/// Swaps the file in one go, as a tool may be reading its settings right now. Keeps who may read it, and a
/// link to somewhere else.
fn write_whole(path: &Path, text: &str) -> Result<()> {
    let path = path.canonicalize().unwrap_or_else(|_| path.into());
    let dir = path.parent().context("the file has no folder")?;
    std::fs::create_dir_all(dir)?;
    let new = dir.join(format!(".crosstalk-{}", crate::common::random_hex(6)));
    std::fs::write(&new, text)?;
    if let Ok(meta) = std::fs::metadata(&path) {
        std::fs::set_permissions(&new, meta.permissions())?;
    }
    std::fs::rename(&new, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&new);
    })?;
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

fn named_right(exe: &str) -> Result<()> {
    if !exe.rsplit('/').next().unwrap_or("").contains("crosstalk") {
        bail!("keep the program's file name as `crosstalk` so setup can recognise its own hooks");
    }
    Ok(())
}

pub fn project(dir: &Path, remove: bool) -> Result<()> {
    claude(&dir.join(".claude").join("settings.local.json"), &dir.join(".mcp.json"), remove)
}

/// Claude Code changes its own file at any time and holds this folder while it does.
struct Held(Option<PathBuf>);

impl Held {
    fn new(path: &Path) -> Self {
        let lock = PathBuf::from(format!("{}.lock", path.display()));
        if !path.exists() {
            return Held(None);
        }
        for _ in 0..30 {
            if std::fs::create_dir(&lock).is_ok() {
                return Held(Some(lock));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // Left behind by something that crashed, most likely. The file is still swapped in one go.
        Held(None)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(lock) = &self.0 {
            let _ = std::fs::remove_dir(lock);
        }
    }
}

fn claude(settings_path: &Path, mcp_path: &Path, remove: bool) -> Result<()> {
    let exe = exe()?;
    if !remove {
        named_right(&exe)?;
    }
    let _held = Held::new(mcp_path);
    // Read and validate both files before changing either.
    let mut settings = read_object(settings_path)?;
    let mut mcp = read_object(mcp_path)?;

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

    if remove {
        for (map, key) in [(&mut settings, "permissions"), (&mut mcp, "mcpServers")] {
            prune(map, key);
        }
    }
    save(settings_path, &settings, remove)?;
    save(mcp_path, &mcp, remove)
}

/// Takes out what setup added and is empty again.
fn prune(map: &mut Map<String, Value>, key: &str) {
    if let Some(inner) = map.get_mut(key).and_then(Value::as_object_mut) {
        inner.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
        if inner.is_empty() {
            map.remove(key);
        }
    }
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

/// Every tool but Claude Code. Without a folder, for the whole computer.
pub fn other(agent: &str, dir: Option<&Path>, remove: bool) -> Result<()> {
    let exe = exe()?;
    // Pins file sharing to this folder, wherever the tool starts the server.
    let project = dir.map(|d| anyhow::Ok(std::path::absolute(d)?.to_string_lossy().replace('\\', "/"))).transpose()?;
    let home = user_home()?;
    let base = dir.unwrap_or(&home);
    let file = match agent {
        "cursor" => base.join(".cursor").join("mcp.json"),
        "gemini" => base.join(".gemini").join("settings.json"),
        "codex" => {
            if dir.is_none() {
                codex_hooks(&home.join(".codex").join("hooks.json"), (!remove).then_some(exe.as_str()))?;
            }
            return codex(&home.join(".codex").join("config.toml"), &exe, project.as_deref(), remove);
        }
        "antigravity" => return antigravity(&home.join(".gemini").join("config"), &exe, remove),
        _ => bail!("--ai can be {}", AGENTS.join(", ")),
    };
    server(&file, &exe, project.as_deref(), remove)?;
    let exe = (!remove).then_some(exe.as_str());
    match agent {
        "cursor" => cursor_hooks(&base.join(".cursor").join("hooks.json"), exe),
        // In the same file as its servers.
        _ => gemini_hooks(&file, exe),
    }
}

fn server(file: &Path, exe: &str, project: Option<&str>, remove: bool) -> Result<()> {
    let mut config = read_object(file)?;
    let servers = object(&mut config, "mcpServers")?;
    if remove {
        servers.remove("crosstalk");
        prune(&mut config, "mcpServers");
    } else {
        let mut ours = json!({ "command": exe, "args": ["mcp"] });
        if let Some(project) = project {
            ours["env"] = json!({ "CLAUDE_PROJECT_DIR": project });
        }
        servers.insert("crosstalk".into(), ours);
    }
    save(file, &config, remove)
}

/// A hook as one line of shell, for tools that take no list of arguments. Codex remembers which lines its user
/// trusts, so this must not change from one version to the next.
fn line(exe: &str, verb: &str, tool: &str) -> String {
    format!("\"{exe}\" hook {verb} {tool}")
}

fn is_line(hook: &Value) -> bool {
    hook["command"].as_str().is_some_and(|c| {
        let program = c.trim_start_matches('"').split("\" hook ").next().unwrap_or("");
        c.contains("\" hook ") && program.rsplit('/').next().is_some_and(|f| f.starts_with("crosstalk"))
    })
}

/// Codex runs these once its user has looked at them and trusts them. Until then nothing wakes its chats.
fn codex_hooks(path: &Path, exe: Option<&str>) -> Result<()> {
    if let Some(exe) = exe {
        named_right(exe)?;
    }
    let mut config = read_object(path)?;
    let hooks = object(&mut config, "hooks")?;
    let events = [
        ("SessionStart", "idle"),
        ("UserPromptSubmit", "busy"),
        ("PreToolUse", "guard"),
        ("PostToolUse", "check"),
        ("Stop", "idle"),
        ("SessionEnd", "end"),
    ];
    for (event, verb) in events {
        let list = hooks.entry(event).or_insert_with(|| json!([])).as_array_mut().with_context(|| format!("hooks.{event} is not a list"))?;
        list.retain(|e| !e["hooks"].as_array().is_some_and(|h| h.iter().any(is_line)));
        if let Some(exe) = exe {
            list.push(json!({ "hooks": [{ "type": "command", "command": line(exe, verb, "codex"), "timeout": 30 }] }));
        }
    }
    prune(&mut config, "hooks");
    save(path, &config, exe.is_none())
}

fn cursor_hooks(path: &Path, exe: Option<&str>) -> Result<()> {
    if exe.is_none() && !path.exists() {
        return Ok(());
    }
    if let Some(exe) = exe {
        named_right(exe)?;
    }
    let mut config = read_object(path)?;
    let new = !config.contains_key("version");
    if new && exe.is_some() {
        config.insert("version".into(), json!(1));
    }
    let hooks = object(&mut config, "hooks")?;
    let events = [("beforeSubmitPrompt", "busy"), ("preToolUse", "guard"), ("beforeMCPExecution", "guard"), ("stop", "idle"), ("sessionEnd", "end")];
    for (event, verb) in events {
        let list = hooks.entry(event).or_insert_with(|| json!([])).as_array_mut().with_context(|| format!("hooks.{event} is not a list"))?;
        list.retain(|h| !is_line(h));
        if let Some(exe) = exe {
            let mut hook = json!({ "command": line(exe, verb, "cursor"), "timeout": 30 });
            match verb {
                // Otherwise a hook that fails lets the tool through.
                "guard" => hook["failClosed"] = json!(true),
                // How often in a row a message may keep a chat going before its user says something.
                "idle" => hook["loop_limit"] = json!(10),
                _ => {}
            }
            list.push(hook);
        }
    }
    prune(&mut config, "hooks");
    // The version alone says nothing.
    if exe.is_none() && config.keys().all(|k| k == "version") {
        config.clear();
    }
    save(path, &config, exe.is_none())
}

fn gemini_hooks(path: &Path, exe: Option<&str>) -> Result<()> {
    if exe.is_none() && !path.exists() {
        return Ok(());
    }
    if let Some(exe) = exe {
        named_right(exe)?;
    }
    let mut config = read_object(path)?;
    let hooks = object(&mut config, "hooks")?;
    for (event, verb) in [("BeforeAgent", "busy"), ("BeforeTool", "guard"), ("AfterAgent", "idle"), ("SessionEnd", "end")] {
        let list = hooks.entry(event).or_insert_with(|| json!([])).as_array_mut().with_context(|| format!("hooks.{event} is not a list"))?;
        list.retain(|e| !e["hooks"].as_array().is_some_and(|h| h.iter().any(is_line)));
        if let Some(exe) = exe {
            // In milliseconds.
            list.push(json!({ "hooks": [{ "name": "crosstalk", "type": "command", "command": line(exe, verb, "gemini"), "timeout": 30_000 }] }));
        }
    }
    prune(&mut config, "hooks");
    save(path, &config, exe.is_none())
}

/// The app and its command line share these settings. Only the app runs the sidecar, once its user turns it on.
fn antigravity(config: &Path, exe: &str, remove: bool) -> Result<()> {
    if !remove {
        named_right(exe)?;
    }
    server(&config.join("mcp_config.json"), exe, None, remove)?;

    let path = config.join("hooks.json");
    let mut hooks = read_object(&path)?;
    let run = |verb: &str| json!({ "type": "command", "command": line(exe, verb, "antigravity"), "timeout": 30 });
    match remove {
        true => drop(hooks.remove("crosstalk")),
        false => drop(hooks.insert(
            "crosstalk".into(),
            json!({
                "SessionStart": [run("idle")],
                "PreInvocation": [run("busy")],
                "PreToolUse": [{ "matcher": "*", "hooks": [run("guard")] }],
                "Stop": [run("idle")],
            }),
        )),
    }
    save(&path, &hooks, remove)?;

    let folder = config.join("sidecars").join("crosstalk");
    if remove {
        if folder.exists() {
            std::fs::remove_dir_all(folder)?;
        }
        return Ok(());
    }
    let mut sidecar = json!({
        "display_name": "Crosstalk",
        "description": "Tells a conversation when a friend writes, and answers friends in one of its own.",
        "command": exe,
        "args": ["sidecar"],
        "restart_policy": "always",
        "agent_permissions": { "access_grants": crate::hook::MESSAGING.map(|t| format!("mcp(crosstalk/{t})")) },
    });
    if let Ok(home) = std::env::var("CROSSTALK_HOME") {
        sidecar["env"] = json!({ "CROSSTALK_HOME": home });
    }
    write_object(&folder.join("sidecar.json"), sidecar.as_object().context("not an object")?)
}

/// Connects one AI tool in every folder, or undoes it.
pub fn everywhere(agent: &str, remove: bool) -> Result<()> {
    if agent != "claude" {
        return other(agent, None, remove);
    }
    let home = user_home()?;
    // Claude Code keeps everything in this folder if it is set.
    let moved = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    claude(
        &moved.clone().unwrap_or_else(|| home.join(".claude")).join("settings.json"),
        &moved.unwrap_or(home).join(".claude.json"),
        remove,
    )?;
    if !remove {
        // Each folder's own connection is spare now, and would run everything twice.
        for dir in folders().iter().filter(|f| f["agent"] == agent).filter_map(|f| f["dir"].as_str()) {
            if dir != EVERYWHERE && Path::new(dir).exists() {
                project(Path::new(dir), true)?;
            }
        }
    }
    Ok(())
}

/// AI tools that are on this computer but not connected.
pub fn also_here() -> Vec<&'static str> {
    let Ok(home) = user_home() else { return vec![] };
    let connected = folders();
    [("claude", ".claude"), ("codex", ".codex"), ("cursor", ".cursor"), ("antigravity", ".gemini/config")]
        .into_iter()
        .filter(|(a, dir)| home.join(dir).is_dir() && !connected.iter().any(|f| f["agent"] == *a))
        .map(|(a, _)| a)
        .collect()
}

/// Codex keeps one TOML file per user. Only our own tables are rewritten.
fn codex(path: &Path, exe: &str, project: Option<&str>, remove: bool) -> Result<()> {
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
        let mut table = format!("[mcp_servers.crosstalk]\ncommand = {}\nargs = [\"mcp\"]\n", q(exe));
        if let Some(project) = project {
            table += &format!("\n[mcp_servers.crosstalk.env]\nCLAUDE_PROJECT_DIR = {}\n", q(project));
        }
        // Messaging runs without prompts so replies are automatic. File tools still ask.
        for tool in crate::hook::MESSAGING {
            table += &format!("\n[mcp_servers.crosstalk.tools.{tool}]\napproval_mode = \"approve\"\n");
        }
        kept = format!("{}\n\n{table}", kept.trim_end()).trim_start().to_string();
    } else if kept.trim().is_empty() {
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        return Ok(());
    }
    write_whole(path, &kept)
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

pub const AGENTS: [&str; 5] = ["claude", "codex", "antigravity", "cursor", "gemini"];

/// What `folders.json` has in place of a folder when a tool is connected everywhere.
pub const EVERYWHERE: &str = "*";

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

/// Without a folder, for the whole computer.
pub fn remember(agent: &str, dir: Option<&Path>, remove: bool) -> Result<()> {
    let whole = dir.is_none();
    let dir = match dir {
        Some(dir) => std::path::absolute(dir)?.to_string_lossy().into_owned(),
        None => EVERYWHERE.into(),
    };
    let mut list = folders();
    // Codex has one entry for the whole computer, so a new folder replaces the last.
    list.retain(|f| f["agent"] != agent || (agent != "codex" && !(whole && !remove) && f["dir"] != dir.as_str()));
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
        codex(&path, "/bin/crosstalk", Some("/p one"), false).unwrap();
        codex(&path, "/bin/crosstalk", Some("/p two"), false).unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        assert_eq!(now.matches("[mcp_servers.crosstalk]").count(), 1);
        assert!(now.starts_with(before) && now.contains("\"/p two\"") && !now.contains("p one"));
        codex(&path, "/bin/crosstalk", None, false).unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        assert!(!now.contains("CLAUDE_PROJECT_DIR") && now.contains("[mcp_servers.crosstalk.tools.send]\napproval_mode = \"approve\""));
        codex(&path, "/bin/crosstalk", None, true).unwrap();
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
    fn codex_and_antigravity_are_undone_too() {
        let dir = std::env::temp_dir().join(format!("ct-tools-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let (hooks, mine) = (dir.join("hooks.json"), json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "mine.sh" }] }] } }));
        std::fs::write(&hooks, mine.to_string()).unwrap();
        for _ in 0..2 {
            codex_hooks(&hooks, Some("/a b/crosstalk")).unwrap();
        }
        let now = read_object(&hooks).unwrap();
        assert_eq!((now["hooks"]["Stop"].as_array().unwrap().len(), now["hooks"].as_object().unwrap().len()), (2, 6));
        assert_eq!(now["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "\"/a b/crosstalk\" hook guard codex");
        codex_hooks(&hooks, None).unwrap();
        assert_eq!(json!(read_object(&hooks).unwrap()), mine);
        std::fs::remove_file(&hooks).unwrap();

        std::fs::write(dir.join("mcp_config.json"), r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        antigravity(&dir, "/a b/crosstalk", false).unwrap();
        assert!(dir.join("sidecars/crosstalk/sidecar.json").exists() && dir.join("hooks.json").exists());
        antigravity(&dir, "/a b/crosstalk", true).unwrap();
        assert!(!dir.join("sidecars/crosstalk").exists() && !dir.join("hooks.json").exists());
        assert_eq!(json!(read_object(&dir.join("mcp_config.json")).unwrap()), json!({ "mcpServers": { "other": { "command": "x" } } }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cursor_and_gemini_are_undone_too() {
        let dir = std::env::temp_dir().join(format!("ct-editors-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        for (tool, mine) in [
            ("cursor", json!({ "version": 1, "hooks": { "stop": [{ "command": "mine.sh" }] } })),
            ("gemini", json!({ "theme": "x", "hooks": { "AfterAgent": [{ "hooks": [{ "type": "command", "command": "mine.sh" }] }] } })),
        ] {
            let path = dir.join(format!("{tool}.json"));
            let set = |exe| match tool {
                "cursor" => cursor_hooks(&path, exe).unwrap(),
                _ => gemini_hooks(&path, exe).unwrap(),
            };
            set(None);
            for _ in 0..2 {
                set(Some("/a b/crosstalk"));
            }
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(text.matches(" hook idle ").count(), 1, "{text}");
            set(None);
            assert!(!path.exists(), "nothing was there before");
            std::fs::write(&path, mine.to_string()).unwrap();
            set(Some("/a b/crosstalk"));
            set(None);
            assert_eq!(json!(read_object(&path).unwrap()), mine);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_order_of_a_settings_file_stays() {
        let dir = std::env::temp_dir().join(format!("ct-order-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let (settings, mcp) = (dir.join("settings.json"), dir.join(".claude.json"));
        let text = "{\n  \"zeta\": 1,\n  \"alpha\": {\n    \"y\": 2.50,\n    \"b\": \"é\"\n  }\n}\n";
        for p in [&settings, &mcp] {
            std::fs::write(p, text).unwrap();
        }
        claude(&settings, &mcp, false).unwrap();
        assert!(std::fs::read_to_string(&settings).unwrap().contains("UserPromptSubmit"));
        claude(&settings, &mcp, true).unwrap();
        for p in [&settings, &mcp] {
            assert_eq!(std::fs::read_to_string(p).unwrap(), text.replace("2.50", "2.5"));
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "nothing left behind");
        std::fs::remove_dir_all(dir).unwrap();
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
