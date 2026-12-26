// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

/// An AI often reads only the first lines of output. The usual `println!` would then stop a command
/// such as `uninstall` halfway.
macro_rules! println {
    ($($t:tt)*) => {{
        let _ = std::io::Write::write_all(&mut std::io::stdout(), format!("{}\n", format_args!($($t)*)).as_bytes());
    }};
}

mod common;
mod daemon;
mod hook;
#[cfg(feature = "hub")]
mod hub;
mod mcp;
mod setup;

use anyhow::{bail, Context, Result};
use common::*;
use serde_json::{json, Value};
use std::path::PathBuf;

/// Every copy carries its terms, including the Windows download, which is a single file.
const LICENCE: &str = concat!(include_str!("../LICENSE.md"), "\n\n", include_str!("../NOTICE"), "\n\n", include_str!("../THIRD-PARTY-NOTICES"));

const HELP: &str = "\
crosstalk: your AI talks to your friends' AI

Start here, in a project folder:
  crosstalk up <invite link>        join, connect this folder, start at login, print what to do next
  crosstalk up                      connect another folder, once you have joined
      --ai claude|codex|cursor|gemini    which AI tool to connect (default: claude)

Everyday:
  crosstalk status [--json]         is it connected, and who is around
  crosstalk invite [room] [--new]   your invite link, or one that leads to a room; --new replaces it
  crosstalk room create <room> [name …]    also: add, remove, leave, close
  crosstalk friend [add|accept|decline|cancel|remove <name>]    friends and friend requests
  crosstalk block <name> [--report <why>]    stop all contact with someone; undo with unblock
  crosstalk safeguard [level]       show or set what friends' messages may lead to: chat, read, edit, full
  crosstalk account                 get a link to sign in on the website
  crosstalk down [--ai …] [folder]   disconnect a folder
  crosstalk uninstall               disconnect every folder and stop Crosstalk
  crosstalk licence                 print the licence, and those of the libraries it uses

The steps of `up`, one at a time:
  crosstalk join <invite link>, crosstalk setup [--ai …] [folder], crosstalk autostart on|off
  crosstalk stop                    stop the bridge until your AI next needs it

Hub owner:
  crosstalk hub serve [--listen 127.0.0.1:8787] [--data DIR]
  crosstalk hub invite <name> --url https://hub.example.com [--data DIR]
  crosstalk hub revoke <name> [--data DIR]
  crosstalk hub link <name> <google-email> [owner] [--data DIR]
  crosstalk hub people [--data DIR]                            everyone here, with their role and state
  crosstalk hub role <name> <role> [--data DIR]                member, admin, owner or a role you made
  crosstalk hub roles [add|delete <role>]                      every role, and what it can do
  crosstalk hub roles <role> <permission> on|off
  crosstalk hub reports [dismiss <number>]                     what people have reported
  crosstalk hub suspend <name> [--data DIR]                    undo, or approve someone waiting, with restore
  crosstalk hub rules [joining open|approval|admins|closed]    who can join; also domains and everyone

Used by AI clients: crosstalk mcp, crosstalk hook <event>, crosstalk daemon";

/// Removes `--name value` from the arguments and returns the value.
fn option(args: &mut Vec<String>, name: &str) -> Result<Option<String>> {
    let Some(i) = args.iter().position(|a| a == name) else { return Ok(None) };
    if i + 1 >= args.len() {
        bail!("{name} needs a value");
    }
    let value = args.remove(i + 1);
    args.remove(i);
    Ok(Some(value))
}

async fn join(link: &str) -> Result<()> {
    let (base, code) = link.split_once("/join#").context("that does not look like an invite link")?;
    let local = ["http://127.0.0.1", "http://localhost"].iter().any(|p| {
        base.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
    });
    if !base.starts_with("https://") && !local {
        bail!("the hub must use https");
    }
    if Config::load().is_ok() {
        bail!("already joined; delete {} to join somewhere else", Config::path().display());
    }
    let res = reqwest::Client::new().post(format!("{base}/api/join")).json(&json!({ "code": code })).send().await?;
    let ok = res.status().is_success();
    let body: Value = res.json().await.context("the hub sent an unreadable reply")?;
    if !ok {
        bail!("{}", body["error"].as_str().unwrap_or("the hub refused the invite"));
    }
    let name = body["name"].as_str().filter(|n| valid_name(n)).context("bad name from hub")?;
    let token = body["token"].as_str().context("no token from hub")?;
    Config { hub: base.into(), name: name.into(), token: token.into(), safeguard: Safeguard::Chat }.save()?;
    // A bridge still running for a previous account must not be reused.
    if let Some(old) = daemon::Local::running().await {
        let _ = old.post("/quit", json!({})).await;
    }
    println!("Joined as {name}.");
    Ok(())
}

fn connect(agent: &str, dir: &std::path::Path) -> Result<()> {
    if agent == "claude" {
        setup::project(dir, false)?;
    } else {
        setup::other(agent, dir, false)?;
    }
    setup::remember(agent, dir, false)
}

async fn ask_hub(cfg: &Config, path: &str, body: Value) -> Result<Value> {
    let res = reqwest::Client::new().post(format!("{}/api/{path}", cfg.hub)).bearer_auth(&cfg.token).json(&body).send().await?;
    let ok = res.status().is_success();
    let body: Value = res.json().await.context("the hub sent an unreadable reply")?;
    if !ok {
        bail!("{}", body["error"].as_str().unwrap_or("the hub refused"));
    }
    Ok(body)
}

enum Link {
    /// They have an account and can sign in as usual.
    Page(String),
    /// Makes their account, with Google.
    Google(String),
    /// Signs them in by itself, on a server without Google.
    Itself(String),
}

async fn account_link(cfg: &Config) -> Result<Link> {
    let body = ask_hub(cfg, "account-link", json!({})).await?;
    let link = body["link"].as_str().context("no link from hub")?.to_string();
    Ok(if body["account"] == true {
        Link::Page(link)
    } else if body["google"] == false {
        Link::Itself(link)
    } else {
        Link::Google(link)
    })
}

/// The whole setup in one step. Running it again is safe, so an AI can simply retry.
async fn up(invite: Option<&str>, agent: &str, dir: &std::path::Path) -> Result<()> {
    if !setup::AGENTS.contains(&agent) {
        bail!("--ai can be {}", setup::AGENTS.join(", "));
    }
    // Project settings in the home folder would connect every chat on the computer.
    if setup::is_home(dir) {
        bail!("this is your home folder; run it again inside a project folder");
    }
    match (Config::load(), invite) {
        (Ok(cfg), Some(link)) if !link.starts_with(&format!("{}/join#", cfg.hub)) => {
            bail!("already joined {} as {}; run `crosstalk uninstall`, then move {} aside, to join somewhere else", cfg.hub, cfg.name, Config::path().display())
        }
        (Ok(cfg), link) => {
            println!("Already joined as {}.", cfg.name);
            // A friend's invite still connects the two of them. A used one, from a retry, changes nothing.
            if let Some((_, code)) = link.and_then(|l| l.split_once("/join#")) {
                if let Ok(done) = ask_hub(&cfg, "people/accept", json!({ "code": code })).await {
                    let friend = done["contact"].as_str().unwrap_or("your friend");
                    match done["waiting"] == true {
                        true => println!("{friend} has been asked to accept you as a friend."),
                        false => println!("You and {friend} can now reach each other."),
                    }
                }
            }
        }
        (Err(_), Some(link)) => join(link).await?,
        (Err(e), None) => return Err(e.context("pass your invite: crosstalk up \"<invite link>\"")),
    }
    connect(agent, dir)?;
    println!("Connected {} for {agent}.", dir.display());
    match setup::autostart(true) {
        Ok(done) => println!("{done}"),
        // Everything else works without it: AI tools start the bridge when they need it.
        Err(e) => println!("Couldn't set it to start at login ({e:#})."),
    }
    let cfg = Config::load()?;
    let state = state().await;
    if state["connected"] != true {
        bail!("set up, but {} can't be reached yet; check with: crosstalk status", cfg.hub);
    }
    println!("Online at {}.\n\nNEXT, FOR THE USER:", cfg.hub);
    if agent == "claude" {
        println!("1. Open a new Claude Code chat in this folder and allow the \"crosstalk\" server. This chat can't use it.");
    } else {
        println!("1. Restart {agent} in this folder and allow the \"crosstalk\" server. Messages don't wake {agent}, and the permission limit doesn't cover it.");
    }
    match account_link(&cfg).await {
        Ok(Link::Page(link)) => println!("2. See rooms and set permission levels on the website: {link}"),
        Ok(Link::Google(link)) => println!("2. Sign in with Google to see rooms and set permission levels. Private link, works once, for 30 minutes: {link}"),
        Ok(Link::Itself(link)) => println!("2. See rooms and set permission levels on the website. Private link that signs them in, works once, for 30 minutes: {link}"),
        // Everything else worked, and a hub may run without website accounts.
        Err(e) => println!("2. Get a website link later with `crosstalk account` ({e:#})."),
    }
    println!("\nYOU CAN DO THIS NOW, IF THE USER WANTS:\n- crosstalk room create <room> [friend …]\n- crosstalk invite [room]\nThen they say \"use the Crosstalk room <room>\" in the new chat.");
    Ok(())
}

#[cfg(feature = "hub")]
async fn hub_command(mut args: Vec<String>) -> Result<()> {
    let data = option(&mut args, "--data")?.map(PathBuf::from).unwrap_or_else(|| home().join("hub"));
    let listen = option(&mut args, "--listen")?.unwrap_or_else(|| "127.0.0.1:8787".into());
    let url = option(&mut args, "--url")?;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["serve"] => hub::serve(data, &listen).await?,
        ["invite", name] => {
            let url = url.context("pass --url with the hub's public address")?;
            println!("{}", hub::invite(&data, name, &url)?);
        }
        ["link", name, email] => hub::link(&data, name, email, false)?,
        ["link", name, email, "owner"] => hub::link(&data, name, email, true)?,
        ["people"] => println!("{}", hub::list(&data)?),
        ["role", name, role] => hub::role(&data, name, role)?,
        ["roles"] => println!("{}", hub::roles(&data, None)?),
        ["roles", "add", role] => println!("{}", hub::roles(&data, Some(hub::RoleChange::Add(role)))?),
        ["roles", "delete", role] => println!("{}", hub::roles(&data, Some(hub::RoleChange::Delete(role)))?),
        ["roles", role, what, on @ ("on" | "off")] => println!("{}", hub::roles(&data, Some(hub::RoleChange::Allow(role, what, on == "on")))?),
        ["reports"] => println!("{}", hub::reports(&data, None)?),
        ["reports", "dismiss", id] => println!("{}", hub::reports(&data, Some(id))?),
        ["suspend", name] => hub::suspend(&data, name, true)?,
        ["restore" | "approve", name] => hub::suspend(&data, name, false)?,
        ["rules"] => println!("{}", hub::rules(&data, None)?),
        ["rules", what, to] => println!("{}", hub::rules(&data, Some((what, to)))?),
        ["revoke", name] => println!("{}", if hub::revoke(&data, name)? { "Revoked." } else { "No such person." }),
        _ => bail!("{HELP}"),
    }
    Ok(())
}

#[cfg(not(feature = "hub"))]
async fn hub_command(_: Vec<String>) -> Result<()> {
    bail!("this build has no hub")
}

/// `--agent` is the older spelling, still in prompts people have copied.
fn ai(args: &mut Vec<String>) -> Result<String> {
    let old = option(args, "--agent")?;
    Ok(option(args, "--ai")?.or(old).unwrap_or_else(|| "claude".into()))
}

fn disconnect(agent: &str, dir: &std::path::Path) -> Result<()> {
    if agent == "claude" {
        setup::project(dir, true)?;
    } else {
        setup::other(agent, dir, true)?;
    }
    setup::remember(agent, dir, true)
}

async fn stop() -> Result<()> {
    write_private(&stop_marker(), b"")?;
    if let Some(local) = daemon::Local::running().await {
        let _ = local.post("/quit", json!({})).await;
    }
    Ok(())
}

/// Everything worth knowing, in one line of JSON.
async fn state() -> Value {
    let folders = setup::folders();
    let Ok(cfg) = Config::load() else {
        return json!({ "joined": false, "damaged": Config::path().exists(), "folders": folders });
    };
    let mut out = json!({ "joined": true, "name": cfg.name, "hub": cfg.hub, "limit": cfg.safeguard, "connected": false, "people": [], "folders": folders });
    match daemon::Local::ensure().await {
        Ok(local) => {
            // A bridge that has just started needs a moment to reach the hub.
            for _ in 0..20 {
                let status = local.get("/status", &[]).await.unwrap_or_default();
                out["connected"] = json!(status["connected"] == true);
                if out["connected"] == true {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            if let Ok(who) = local.get("/who", &[]).await {
                let people = who["people"].as_array().cloned().unwrap_or_default();
                out["people"] = people.into_iter().filter(|p| !p["name"].as_str().unwrap_or("#").starts_with('#')).collect();
            }
        }
        Err(e) => out["error"] = json!(format!("{e:#}")),
    }
    out
}

async fn command(mut args: Vec<String>) -> Result<()> {
    if args.is_empty() {
        println!("{HELP}");
        return Ok(());
    }
    // Otherwise a folder-taking command would connect a folder called "--help".
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let verb = args.remove(0);
    let folder = |args: &[String]| args.first().map(PathBuf::from).map(Ok).unwrap_or_else(std::env::current_dir);
    match verb.as_str() {
        "hub" => hub_command(args).await?,
        "daemon" => daemon::run().await?,
        "mcp" => mcp::run().await?,
        "join" => join(args.first().context("pass the invite link")?).await?,
        "up" => {
            let agent = ai(&mut args)?;
            // The invite and the folder are both optional, and only one of them looks like a link.
            let invite = args.iter().position(|a| a.contains("://")).map(|i| args.remove(i));
            up(invite.as_deref(), &agent, &folder(&args)?).await?;
        }
        "setup" | "unsetup" | "down" => {
            let agent = ai(&mut args)?;
            let dir = folder(&args)?;
            if verb == "setup" {
                Config::load()?;
                connect(&agent, &dir)?;
                println!("Connected {} for {agent}. Open a new chat there and allow the \"crosstalk\" server.", dir.display());
            } else {
                disconnect(&agent, &dir)?;
                println!("Disconnected {} for {agent}.", dir.display());
            }
        }
        "uninstall" => {
            for f in setup::folders() {
                let (agent, dir) = (f["agent"].as_str().unwrap_or(""), PathBuf::from(f["dir"].as_str().unwrap_or("")));
                // A folder that has since been deleted has nothing to undo.
                if dir.exists() {
                    disconnect(agent, &dir)?;
                    println!("Disconnected {} for {agent}.", dir.display());
                }
            }
            if let Err(e) = setup::autostart(false) {
                println!("Not starting at login ({e:#}).");
            }
            stop().await?;
            println!("Crosstalk is off. To finish, delete {} and {}.", std::env::current_exe()?.display(), home().display());
        }
        "account" => {
            match account_link(&Config::load()?).await? {
                Link::Page(link) => println!("You already have an account. Sign in at {link}"),
                Link::Google(link) => println!("Make your account with Google (link works once, for 30 minutes, keep it private):\n{link}"),
                Link::Itself(link) => println!("Open this to sign in (link works once, for 30 minutes, keep it private):\n{link}"),
            }
        }
        "friend" | "friends" => {
            let cfg = Config::load()?;
            match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
                [] | ["list"] => {
                    let res = reqwest::Client::new().get(format!("{}/api/friends", cfg.hub)).bearer_auth(&cfg.token).send().await?;
                    println!("{}", serde_json::to_string_pretty(&res.json::<Value>().await?)?);
                }
                [action, name] => {
                    let what = mcp::friend_path(action)?;
                    let done = ask_hub(&cfg, what, json!({ "name": name })).await?;
                    println!("{}", mcp::friend_done(action, name, &done));
                }
                _ => bail!("use: crosstalk friend [add|accept|decline|cancel|remove <name>]"),
            }
        }
        "room" => {
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            let [action, room, people @ ..] = &words[..] else { bail!("use: crosstalk room create|add|remove|leave|close <room> [name …]") };
            if *action == "use" {
                bail!("a room is used from inside a chat: ask your AI to use the Crosstalk room {room}");
            }
            let local = daemon::Local::ensure().await?;
            println!("{}", mcp::manage(&local, action, room.trim_start_matches('#'), people, None).await?);
        }
        "invite" => {
            let fresh = args.iter().position(|a| a == "--new").map(|i| args.remove(i)).is_some();
            let room = args.first().map(|r| r.trim_start_matches('#')).unwrap_or("");
            let done = ask_hub(&Config::load()?, "people/add", json!({ "room": room, "fresh": fresh })).await?;
            let what = if room.is_empty() { "Friends sign up with this link and are connected to you".into() } else { format!("Whoever opens this link joins {room}. It lasts 7 days") };
            println!("{what}:\n{}\nJoined through you so far: {}.", done["link"].as_str().context("no link from hub")?, done["joined_through_you"]);
        }
        "block" | "unblock" => {
            let report = option(&mut args, "--report")?;
            let name = args.first().context("say who, by name")?;
            ask_hub(&Config::load()?, "people/block", json!({ "name": name, "undo": verb == "unblock", "report": report })).await?;
            println!("{} {name}.", if verb == "block" { "Blocked" } else { "Unblocked" });
        }
        "safeguard" => {
            let mut cfg = Config::load()?;
            if let Some(level) = args.first() {
                cfg.safeguard = level.parse()?;
                cfg.save()?;
            }
            println!("safeguard: {}", serde_json::to_value(cfg.safeguard)?.as_str().unwrap_or("?"));
        }
        "autostart" => match args.first().map(String::as_str) {
            Some("on") => println!("{}", setup::autostart(true)?),
            Some("off") => println!("{}", setup::autostart(false)?),
            _ => bail!("use: crosstalk autostart on|off"),
        },
        "status" if args.first().map(String::as_str) == Some("--json") => println!("{}", state().await),
        "status" => {
            let local = daemon::Local::ensure().await?;
            println!("{}", serde_json::to_string_pretty(&local.get("/status", &[]).await?)?);
            match local.get("/who", &[]).await {
                Ok(who) => println!("{}", serde_json::to_string_pretty(&who)?),
                Err(e) => println!("{e}"),
            }
        }
        "stop" => {
            stop().await?;
            println!("Stopped.");
        }
        "help" | "--help" | "-h" => println!("{HELP}"),
        "licence" | "license" => println!("{LICENCE}"),
        "--version" => println!("crosstalk {}", env!("CARGO_PKG_VERSION")),
        other => bail!("unknown command {other}\n\n{HELP}"),
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Hooks communicate through their exit code, so they are handled apart.
    if args.first().map(String::as_str) == Some("hook") {
        let code = hook::run(args.get(1).map(String::as_str).unwrap_or("")).await;
        std::process::exit(code);
    }
    if let Err(e) = command(args).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
