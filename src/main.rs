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
mod project;
mod setup;
mod share;
mod sidecar;
mod signin;
mod update;

use anyhow::{bail, Context, Result};
use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Every copy carries its terms, including the Windows download, which is a single file.
const LICENCE: &str = concat!(include_str!("../LICENSE.md"), "\n\n", include_str!("../NOTICE"), "\n\n", include_str!("../THIRD-PARTY-NOTICES"));

const HELP: &str = "\
crosstalk: your AI talks to your friends' AI

Start here:
  crosstalk up https://getcrosstalk.app    install into your AI tool and sign in, or make your account, in the browser
  crosstalk up <invite link>        the same with an invite made for you, without the browser
  crosstalk up                      connect another AI tool, once you have joined
      --ai claude|codex|antigravity|cursor|gemini    which one (default: claude)
      <folder>                      connect this folder only

Everyday:
  crosstalk status [--json]         is it connected, and who is around
  crosstalk invite [room] [--new]   your invite link, or one that leads to a room; --new replaces it
  crosstalk room create <room> [name …]    also: add, remove, leave, close
  crosstalk friend [add|accept|decline|cancel|remove <name>]    friends and friend requests
  crosstalk block <name> [--report <why>]    stop all contact with someone; undo with unblock
  crosstalk safeguard [level]       show or set what friends' messages may lead to: chat, read, edit, full
  crosstalk update [on|off]         install the latest version now; it also updates by itself unless you turn that off
  crosstalk account                 get a link to sign in on the website
  crosstalk skip <folder> [--undo]  leave a folder out, so chats there have no Crosstalk
  crosstalk down [--ai …] [folder]  disconnect an AI tool, or one folder of it
  crosstalk uninstall               disconnect everything and stop Crosstalk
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
  crosstalk hub rules [joining anyone|open|approval|admins|closed]    who can join; also domains and everyone

Used by AI tools: crosstalk mcp, crosstalk hook <event> [codex|antigravity|cursor|gemini], crosstalk sidecar, crosstalk signin, crosstalk daemon";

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

/// The server a link leads to, and the code in it, which is empty for the server's own address.
fn parts(link: &str) -> Result<(&str, &str)> {
    let (base, code) = link.split_once("/join#").unwrap_or((link.trim_end_matches('/'), ""));
    let local = ["http://127.0.0.1", "http://localhost"].iter().any(|p| {
        base.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
    });
    if !base.starts_with("https://") && !local {
        bail!("the hub must use https");
    }
    // Only an address: anything after it is a mistake, such as half a link.
    if base.splitn(4, '/').nth(3).is_some() || base.contains(['#', '?']) {
        bail!("that does not look like an invite link or a server's address");
    }
    Ok((base, code))
}

/// A sign-up link from a friend. The longer codes are setup invites.
const SIGN_UP: usize = 16;

async fn join(link: &str) -> Result<()> {
    let (base, code) = parts(link)?;
    if code.is_empty() {
        bail!("that does not look like an invite link");
    }
    println!("Joined as {}.", join_with(base, code, "").await?);
    Ok(())
}

/// Swaps a code for this computer's own key. The proof goes with codes the browser brings.
async fn join_with(base: &str, code: &str, proof: &str) -> Result<String> {
    if Config::load().is_ok() {
        bail!("already joined; delete {} to join somewhere else", Config::path().display());
    }
    let res = reqwest::Client::new().post(format!("{base}/api/join")).json(&json!({ "code": code, "proof": proof })).send().await?;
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
        let _ = old.quit().await;
    }
    Ok(name.into())
}

/// Without a folder, for the whole computer.
fn connect(agent: &str, dir: Option<&Path>) -> Result<()> {
    match (agent, dir) {
        (_, None) => setup::everywhere(agent, false)?,
        ("claude", Some(dir)) => setup::project(dir, false)?,
        (_, Some(dir)) => setup::other(agent, Some(dir), false)?,
    }
    setup::remember(agent, dir, false)
}

fn place(dir: Option<&Path>) -> String {
    dir.map_or("every folder".into(), |d| d.display().to_string())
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
    /// Makes their account, once they have signed in with Google or GitHub.
    Fresh(String),
    /// Signs them in by itself, on a server without either.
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
        Link::Fresh(link)
    })
}

/// The same words as `invitation` in account.html.
fn invitation(link: &str) -> String {
    format!("I'm using Crosstalk, so my AI can talk to yours while we work. Open my link, sign in, and paste the prompt you get into your AI: {link}")
}

/// The whole setup in one step. Running it again is safe, so an AI can simply retry.
async fn up(invite: Option<&str>, agent: &str, dir: Option<&Path>) -> Result<()> {
    if !setup::AGENTS.contains(&agent) {
        bail!("--ai can be {}", setup::AGENTS.join(", "));
    }
    // Its settings there would connect some chats twice.
    let dir = dir.filter(|d| !setup::is_home(d) && agent != "antigravity");
    if dir.is_some_and(|d| !d.is_dir()) {
        bail!("there is no folder {}", place(dir));
    }
    let to = invite.map(parts).transpose()?;
    match (Config::load(), to) {
        (Ok(cfg), Some((hub, _))) if hub != cfg.hub => {
            bail!("already joined {} as {}; run `crosstalk uninstall`, then move {} aside, to join somewhere else", cfg.hub, cfg.name, Config::path().display())
        }
        (Ok(cfg), to) => {
            println!("Already joined as {}.", cfg.name);
            // A friend's invite still connects the two of them. A used one, from a retry, changes nothing.
            if let Some((_, code)) = to.filter(|(_, code)| !code.is_empty()) {
                if let Ok(done) = ask_hub(&cfg, "people/accept", json!({ "code": code })).await {
                    let friend = done["contact"].as_str().unwrap_or("your friend");
                    match done["waiting"] == true {
                        true => println!("{friend} has been asked to accept you as a friend."),
                        false => println!("You and {friend} can now reach each other."),
                    }
                }
            }
        }
        (Err(_), Some((hub, code))) if code.is_empty() || code.len() == SIGN_UP => {
            signin::check(hub).await?;
            // Connected first, so a new chat has Crosstalk however long signing in takes.
            connect(agent, dir)?;
            if !signin::run(hub, code).await? {
                return Ok(());
            }
            println!("Signed in as {}.", Config::load()?.name);
        }
        (Err(_), Some((hub, code))) => println!("Joined as {}.", join_with(hub, code, "").await?),
        (Err(e), None) => return Err(e.context("say which server: crosstalk up https://getcrosstalk.app")),
    }
    connect(agent, dir)?;
    println!("Connected {} for {agent}.", place(dir));
    if dir.is_none() {
        println!("Chats in a folder you want to keep out of this: crosstalk skip <folder>. To connect one folder only: crosstalk down, then crosstalk up <folder>.");
    }
    match setup::autostart(true) {
        Ok(done) => println!("{done}"),
        // Everything else works without it: AI tools start the bridge when they need it.
        Err(e) => println!("Couldn't set it to start at login ({e:#})."),
    }
    if update::on() {
        println!("Crosstalk keeps itself up to date. To turn that off: crosstalk update off");
    }
    let cfg = Config::load()?;
    let state = state().await;
    if state["connected"] != true {
        bail!("set up, but {} can't be reached yet; check with: crosstalk status", cfg.hub);
    }
    println!("Online at {}.\n\nNEXT, FOR THE USER:", cfg.hub);
    match (agent, dir) {
        ("claude", None) => println!("1. Open a new Claude Code chat, in any folder. Chats that are open now can't use Crosstalk."),
        ("claude", _) => println!("1. Open a new Claude Code chat in this folder and allow the \"crosstalk\" server. This chat can't use it."),
        ("codex", None) => println!("1. Restart Codex, type /hooks in it and trust the hooks from Crosstalk. Until then nothing wakes its chats, and the permission limit doesn't cover them."),
        ("antigravity", _) => println!("1. Restart Antigravity, open Automations and turn on Crosstalk. Until then nothing wakes its conversations."),
        ("cursor", _) => println!("1. Restart Cursor and allow the \"crosstalk\" server. A Cursor chat sees new messages when it finishes what it is doing. Nothing can wake one that is idle."),
        _ => println!("1. Restart Gemini CLI and allow the \"crosstalk\" server. A chat sees new messages when it finishes what it is doing. Nothing can wake one that is idle. Google now offers Antigravity in place of Gemini CLI, and Crosstalk can wake that."),
    }
    match account_link(&cfg).await {
        Ok(Link::Page(link)) => println!("2. See rooms and set permission levels on the website: {link}"),
        Ok(Link::Fresh(link)) => println!("2. Sign in on the website to see rooms and set permission levels. Private link, works once, for 30 minutes: {link}"),
        Ok(Link::Itself(link)) => println!("2. See rooms and set permission levels on the website. Private link that signs them in, works once, for 30 minutes: {link}"),
        // Everything else worked, and a hub may run without website accounts.
        Err(e) => println!("2. Get a website link later with `crosstalk account` ({e:#})."),
    }
    if setup::AGENTS[..3].contains(&agent) {
        println!("3. Friends' messages are answered in the background from now on, with {agent} and nothing but the conversation itself. The switch and the hourly limit are under Settings on the website.");
    }
    let more = setup::also_here();
    if !more.is_empty() {
        println!("\nAlso on this computer: {}. To connect one, if the user wants: crosstalk up --ai {}", more.join(", "), more[0]);
    }
    println!("\nYOU CAN DO THIS NOW, IF THE USER WANTS:\n- crosstalk room create <room> [friend …]\n- crosstalk invite [room]\nThen they say \"use the Crosstalk room <room>\" in the new chat.");
    // Some servers, and some roles, don't let this person bring anyone in.
    if let Some(link) = ask_hub(&cfg, "people/add", json!({ "room": "" })).await.ok().as_ref().and_then(|d| d["link"].as_str()) {
        println!("\nTO BRING PEOPLE IN: show the user this message, for them to paste into Slack, Discord or an email. Don't post it yourself. Whoever opens the link can become their friend, so it belongs only where they know everyone.\n\n{}", invitation(link));
    }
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

fn disconnect(agent: &str, dir: Option<&Path>) -> Result<()> {
    match (agent, dir) {
        (_, None) => setup::everywhere(agent, true)?,
        ("claude", Some(dir)) => setup::project(dir, true)?,
        (_, Some(dir)) => setup::other(agent, Some(dir), true)?,
    }
    setup::remember(agent, dir, true)
}

async fn stop() -> Result<()> {
    write_private(&stop_marker(), b"")?;
    if let Some(local) = daemon::Local::running().await {
        let _ = local.quit().await;
    }
    Ok(())
}

async fn update_now(what: Option<&str>) -> Result<()> {
    match what {
        Some(on @ ("on" | "off")) => {
            update::set(on == "on")?;
            match (on, update::cannot()) {
                ("off", _) => println!("Crosstalk no longer updates itself. Run `crosstalk update` when you want the latest version."),
                (_, Some(why)) => println!("On, but {why}."),
                _ => println!("Crosstalk updates itself, a few minutes after it starts and then every few hours."),
            }
            return Ok(());
        }
        Some(_) => bail!("use: crosstalk update [on|off]"),
        None => {}
    }
    if let Some(why) = update::cannot() {
        bail!("{why}");
    }
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(300)).build()?;
    let Some(ready) = update::fetch(&http, &Config::load()?.hub).await? else {
        println!("crosstalk {} is the latest version.", env!("CARGO_PKG_VERSION"));
        return Ok(());
    };
    let version = ready.version.clone();
    let exe = ready.install()?;
    // The new program replaces the bridge the old one started. One that was stopped stays that way.
    if daemon::Local::running().await.is_some() {
        std::process::Command::new(exe).args(["status", "--json"]).output()?;
    }
    println!("Updated to {version}. Chats that are open keep working; new ones use the new version.");
    Ok(())
}

/// Everything worth knowing, in one line of JSON.
async fn state() -> Value {
    let folders = setup::folders();
    let Ok(cfg) = Config::load() else {
        return json!({ "joined": false, "damaged": Config::path().exists(), "folders": folders });
    };
    let mut out = json!({ "joined": true, "name": cfg.name, "hub": cfg.hub, "limit": cfg.safeguard, "version": env!("CARGO_PKG_VERSION"), "updates": update::on(), "connected": false, "people": [], "folders": folders });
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
    match verb.as_str() {
        "hub" => hub_command(args).await?,
        "daemon" => daemon::run().await?,
        "mcp" => mcp::run().await?,
        "join" => join(args.first().context("pass the invite link")?).await?,
        "up" => {
            let agent = ai(&mut args)?;
            // The invite and the folder are both optional, and only one of them looks like a link.
            let invite = args.iter().position(|a| a.contains("://")).map(|i| args.remove(i));
            up(invite.as_deref(), &agent, args.first().map(Path::new)).await?;
        }
        "setup" | "unsetup" | "down" => {
            let agent = ai(&mut args)?;
            let dir = args.first().map(Path::new);
            if verb == "setup" {
                Config::load()?;
                connect(&agent, dir)?;
                println!("Connected {} for {agent}. Open a new chat there.", place(dir));
            } else {
                // Before it could be connected everywhere, this meant the current folder.
                let here = std::env::current_dir()?;
                let whole = setup::folders().iter().any(|f| f["agent"] == agent.as_str() && f["dir"] == setup::EVERYWHERE);
                let dir = dir.or((!whole).then_some(here.as_path()));
                disconnect(&agent, dir)?;
                println!("Disconnected {} for {agent}.", place(dir));
            }
        }
        "skip" => {
            let undo = args.iter().position(|a| a == "--undo").map(|i| args.remove(i)).is_some();
            let dir = args.first().map(PathBuf::from).context("say which folder")?;
            leave_out(&dir, undo)?;
            match undo {
                true => println!("New chats in {} have Crosstalk again.", dir.display()),
                false => println!("New chats in {} have no Crosstalk. To take this back: crosstalk skip <folder> --undo", dir.display()),
            }
        }
        "sidecar" => sidecar::run().await?,
        "signin" => signin::listen(args.first().context("say which server")?, args.get(1).map_or("", String::as_str)).await?,
        "uninstall" => {
            for f in setup::folders() {
                let (agent, dir) = (f["agent"].as_str().unwrap_or(""), Path::new(f["dir"].as_str().unwrap_or("")));
                let dir = (dir != Path::new(setup::EVERYWHERE)).then_some(dir);
                // A folder that has since been deleted has nothing to undo.
                if dir.is_none_or(Path::exists) {
                    disconnect(agent, dir)?;
                    println!("Disconnected {} for {agent}.", place(dir));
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
                Link::Fresh(link) => println!("Make your account: open this and sign in with Google or GitHub (link works once, for 30 minutes, keep it private):\n{link}"),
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
            println!("safeguard: {}", cfg.safeguard.as_str());
            let here = project::rules(&std::env::current_dir()?);
            if here.level < cfg.safeguard {
                println!("in this project: {}, from its {}", here.level.as_str(), project::FILE);
            }
            if !here.share {
                println!("this project's {} keeps its files from being sent", project::FILE);
            }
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
        "update" => update_now(args.first().map(String::as_str)).await?,
        #[cfg(feature = "hub")]
        "release" => match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["new-key"] => {
                let (secret, public) = update::publish::new_key();
                println!("{secret}\n{public}");
            }
            ["sign", dir, version] => update::publish::sign(dir.as_ref(), version, &std::io::read_to_string(std::io::stdin())?)?,
            _ => bail!("use: crosstalk release new-key, or crosstalk release sign <folder> <version> with the key on standard input"),
        },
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
        let code = hook::run(args.get(1).map(String::as_str).unwrap_or(""), args.get(2).map(String::as_str).unwrap_or("")).await;
        std::process::exit(code);
    }
    if let Err(e) = command(args).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
