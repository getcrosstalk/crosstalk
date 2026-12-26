// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! The central hub: invites, presence, routing, the log and short-lived files.

use crate::common::*;
use anyhow::{bail, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as UrlPath, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, Notify};

const FILE_TTL_SECS: u64 = 7 * 24 * 3600;
const FILE_QUOTA: u64 = 2 * 1024 * 1024 * 1024;
const INVITE_TTL_SECS: u64 = 7 * 24 * 3600;
#[path = "accounts.rs"]
mod accounts;
#[path = "friends.rs"]
mod friends;
#[path = "github.rs"]
mod github;
#[path = "people.rs"]
mod people;
#[path = "profiles.rs"]
mod profiles;
#[path = "rooms.rs"]
mod rooms;
#[path = "site.rs"]
mod site;
#[path = "standing.rs"]
mod standing;
#[path = "waiting.rs"]
mod waiting;

const SENDS_PER_MINUTE: usize = 60;
const SENDER_FILE_QUOTA: u64 = 300 * 1024 * 1024;
const PARALLEL_UPLOADS: usize = 3;
const UPLOAD_SECONDS: u64 = 90;
/// How long a computer has to confirm a message before the next one is tried.
const ACK_WAIT: Duration = Duration::from_secs(5);
/// How long someone's messages are held back after a computer had no space for one, unless it makes some.
const HOLD: Duration = Duration::from_secs(60);

struct Conn {
    serial: u64,
    out: mpsc::Sender<String>,
    listening: bool,
    sessions: Vec<Session>,
    /// Unread messages on their computer by room, with direct ones under "".
    unread: HashMap<String, u32>,
    /// None until a bridge new enough to apply room choices reports in.
    limit: Option<Safeguard>,
    /// The setting their computer applies. None from a bridge too old to have it.
    answers: Option<bool>,
    /// Whether their computer applies a level per friend. False from a bridge too old to.
    per_friend: bool,
    /// Whether their computer shares direct messages between chats. False from a bridge too old to.
    shares: bool,
    /// How answering in the background is going. None from a bridge too old to do it.
    background: Option<Background>,
    /// Friends who need an answer from this person themselves.
    asks: Vec<String>,
    /// The Crosstalk on their computer, and whether it updates itself. Both unknown from an old one.
    version: Option<String>,
    updates: Option<bool>,
    /// Senders still being answered, by message.
    acks: HashMap<i64, oneshot::Sender<()>>,
    /// Told when there is a message for them in `waiting`.
    post: Arc<Notify>,
}

/// `state` is on, off, asking (their user approves each message), failed, missing (no AI tool found) or full
/// (the hourly limit).
#[derive(Serialize, Deserialize)]
struct Background {
    state: String,
    ai: Option<String>,
    found: Vec<String>,
}

impl Background {
    fn makes_sense(&self) -> bool {
        let known = |a: &String| crate::daemon::ANSWERERS.contains(&a.as_str());
        ["on", "off", "asking", "failed", "missing", "full"].contains(&self.state.as_str()) && self.ai.iter().all(known) && self.found.iter().all(known)
    }
}

struct Hub {
    db: Mutex<Connection>,
    conns: Mutex<HashMap<String, Conn>>,
    rate: Mutex<HashMap<String, Vec<Instant>>>,
    files: PathBuf,
    uploads: tokio::sync::Semaphore,
    google: accounts::Google,
    github: github::GitHub,
    /// Run for anyone to use: nobody manages the server on the website, only on its command line.
    hosted: bool,
}

impl Hub {
    /// Whether people sign in with an account they have elsewhere. If not, their computer signs them in.
    fn has_sign_in(&self) -> bool {
        self.google.on() || self.github.on()
    }
}

type App = Arc<Hub>;

struct Fail(StatusCode, String);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl<E: std::fmt::Display> From<E> for Fail {
    fn from(e: E) -> Self {
        eprintln!("hub error: {e}");
        Fail(StatusCode::INTERNAL_SERVER_ERROR, "the hub hit an internal error".into())
    }
}

fn fail(code: StatusCode, msg: impl Into<String>) -> Fail {
    Fail(code, msg.into())
}

pub fn open_db(data: &Path) -> Result<Connection> {
    create_private_dir(data)?;
    create_private_dir(&data.join("files"))?;
    let db = Connection::open(data.join("hub.db"))?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY, token TEXT NOT NULL UNIQUE, created INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS invites(code TEXT PRIMARY KEY, name TEXT NOT NULL, expires INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS messages(id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL,
             sender TEXT NOT NULL, recipient TEXT NOT NULL, text TEXT NOT NULL, reply_to INTEGER,
             file_id TEXT, file_name TEXT, file_size INTEGER, delivered TEXT NOT NULL DEFAULT '');
         CREATE TABLE IF NOT EXISTS files(id TEXT PRIMARY KEY, ts INTEGER NOT NULL, sender TEXT NOT NULL,
             recipient TEXT NOT NULL, name TEXT NOT NULL, size INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS messages_to ON messages(recipient, ts);
         CREATE INDEX IF NOT EXISTS messages_from ON messages(sender);",
    )?;
    db.execute_batch(accounts::SCHEMA)?;
    db.execute_batch(rooms::SCHEMA)?;
    rooms::upgrade(&db)?;
    people::upgrade(&db)?;
    friends::upgrade(&db)?;
    profiles::upgrade(&db)?;
    standing::upgrade(&db)?;
    waiting::upgrade(&db)?;
    db.execute_batch(github::SCHEMA)?;
    Ok(db)
}

/// Creates a single-use invite and returns the link to send to a friend.
pub fn invite(data: &Path, name: &str, public_url: &str) -> Result<String> {
    if !valid_name(name) {
        bail!("names are 1-24 characters of a-z, 0-9, - or _ (and not \"all\")");
    }
    let db = open_db(data)?;
    let taken: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM users WHERE name=?1)", [name], |r| r.get(0))?;
    if taken {
        bail!("{name} has already joined; run `crosstalk hub revoke {name}` first to re-invite them");
    }
    let code = random_hex(16);
    db.execute("DELETE FROM invites WHERE name=?1", [name])?;
    db.execute(
        "INSERT INTO invites(code,name,expires) VALUES(?1,?2,?3)",
        params![sha256_hex(&code), name, now() + INVITE_TTL_SECS],
    )?;
    Ok(format!("{}/join#{code}", public_url.trim_end_matches('/')))
}

pub fn revoke(data: &Path, name: &str) -> Result<bool> {
    let db = open_db(data)?;
    let gone = standing::remove_everywhere(&db, name)? > 0;
    if gone {
        standing::log(&db, SERVER, "removed", name)?;
    }
    Ok(gone)
}

/// How changes made on the server's own command line appear in the log. Not a name anyone can have.
const SERVER: &str = "(server)";

/// One line for each person: name, role, state, email and whether they have joined.
pub fn list(data: &Path) -> Result<String> {
    let mut out = format!("{:<25}{:<25}{:<11}{:<11}{}\n", "NAME", "ROLE", "STATE", "COMPUTER", "ACCOUNT");
    for p in standing::people(&open_db(data)?)? {
        let word = |k: &str| p[k].as_str().unwrap_or("").to_string();
        let state = if p["computer"] == false && p["account"] == false { "invited".into() } else { word("state") };
        out += &format!("{:<25}{:<25}{:<11}{:<11}{}\n", word("name"), word("role"), state, if p["computer"] == true { "yes" } else { "no" }, word("email"));
    }
    Ok(out.trim_end().into())
}

fn on_command_line<T: serde::de::DeserializeOwned>(word: &str, choices: &str) -> Result<T> {
    serde_json::from_value(json!(word)).with_context(|| format!("{word:?} is not one of: {choices}"))
}

pub fn role(data: &Path, name: &str, role: &str) -> Result<()> {
    let db = open_db(data)?;
    if !standing::exists(&db, name)? {
        bail!("nobody here is called {name}; invite them first");
    }
    let Some(role) = standing::role_named(&db, role)? else { bail!("there is no role called {role}; see them with: crosstalk hub roles") };
    standing::set_role(&db, name, &role.name)?;
    Ok(standing::log(&db, SERVER, &format!("made {}", role.name), name)?)
}

/// What to do to the roles themselves.
pub enum RoleChange<'a> {
    Add(&'a str),
    Delete(&'a str),
    Allow(&'a str, &'a str, bool),
}

/// Shows every role with what it can do, after changing one if asked.
pub fn roles(data: &Path, change: Option<RoleChange>) -> Result<String> {
    let mut db = open_db(data)?;
    let tx = db.transaction()?;
    let done = match change {
        None => None,
        Some(RoleChange::Add(name)) => {
            // It starts with what members can do.
            let member = standing::role_named(&tx, standing::MEMBER)?.context("the member role is missing")?;
            standing::define(&tx, name, member.everyday().into_iter().collect(), true)?;
            Some(("added the role", name.to_string()))
        }
        Some(RoleChange::Delete(name)) => {
            standing::delete_role(&tx, name)?;
            Some(("deleted the role", name.to_string()))
        }
        Some(RoleChange::Allow(name, what, on)) => {
            let what = on_command_line(what, "rooms, invite, direct, files, add, suspend, remove, reports, rules, roles")?;
            let role = standing::role_named(&tx, name)?.with_context(|| format!("there is no role called {name}"))?;
            let mut can = role.can.clone();
            if on { can.insert(what) } else { can.remove(&what) };
            standing::define(&tx, &role.name, can, false)?;
            Some(("changed the role", role.name))
        }
    };
    if let Some((what, about)) = done {
        standing::log(&tx, SERVER, what, &about)?;
    }
    let mut out = format!("{:<25}{:<8}CAN", "ROLE", "PEOPLE");
    for (role, people) in standing::roles(&tx)? {
        let can: Vec<String> = role.can.iter().map(standing::text).collect();
        out += &format!("\n{:<25}{people:<8}{}", role.name, if role.is_owner() { "everything".into() } else { can.join(" ") });
    }
    tx.commit()?;
    Ok(out)
}

/// What people have reported, after dismissing one if asked.
pub fn reports(data: &Path, dismiss: Option<&str>) -> Result<String> {
    let db = open_db(data)?;
    if let Some(id) = dismiss {
        let about: Option<String> = db
            .query_row("DELETE FROM reports WHERE id=?1 RETURNING whom", [id.parse::<i64>().context("give the report's number")?], |r| r.get(0))
            .optional()?;
        let Some(about) = about else { bail!("there is no report {id}") };
        standing::log(&db, SERVER, "dismissed a report about", &about)?;
    }
    let lines: Vec<String> = people::reports(&db)?
        .iter()
        .map(|r| {
            // Written by whoever reported, so it can't be allowed to control the terminal.
            let reason: String = r["reason"].as_str().unwrap_or("").chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            format!("{}  {} reported {}: {reason}", r["id"], r["by"].as_str().unwrap_or(""), r["about"].as_str().unwrap_or(""))
        })
        .collect();
    Ok(if lines.is_empty() { "No reports.".into() } else { lines.join("\n") })
}

pub fn suspend(data: &Path, name: &str, on: bool) -> Result<()> {
    let db = open_db(data)?;
    if !standing::exists(&db, name)? {
        bail!("nobody here is called {name}");
    }
    standing::set_state(&db, name, if on { standing::State::Suspended } else { standing::State::Ok })?;
    Ok(standing::log(&db, SERVER, if on { "suspended" } else { "restored" }, name)?)
}

/// Shows the rules, after changing one if asked.
pub fn rules(data: &Path, change: Option<(&str, &str)>) -> Result<String> {
    let db = open_db(data)?;
    let mut rules = standing::rules(&db)?;
    if let Some((what, to)) = change {
        match what {
            "joining" => rules.joining = on_command_line(to, "anyone, open, approval, admins, closed")?,
            "rooms" => bail!("who can make rooms belongs to a role now, for example: crosstalk hub roles member rooms off"),
            "domains" => rules.domains = if to == "any" { vec![] } else { to.split(',').map(str::to_string).collect() },
            "everyone" => rules.everyone = match to { "on" => true, "off" => false, _ => bail!("everyone can be on or off") },
            _ => bail!("the rules are joining, domains and everyone"),
        }
        standing::set_rules(&db, rules)?;
        standing::log(&db, SERVER, "changed the rules", "")?;
        rules = standing::rules(&db)?;
    }
    let word = |v: Value| v.as_str().unwrap_or("").to_string();
    Ok(format!(
        "joining   {}\ndomains   {}\neveryone  {}",
        word(json!(rules.joining)),
        if rules.domains.is_empty() { "any".into() } else { rules.domains.join(",") },
        if rules.everyone { "on" } else { "off" }
    ))
}

/// Lets a Google account sign in to the website as `name`.
pub fn link(data: &Path, name: &str, email: &str, owner: bool) -> Result<()> {
    accounts::link(&open_db(data)?, name, email, owner)
}

pub async fn serve(data: PathBuf, listen: &str) -> Result<()> {
    let app = router(&data)?;
    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("cannot listen on {listen}"))?;
    println!("crosstalk hub listening on {}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}

fn router(data: &Path) -> Result<Router> {
    let db = open_db(data)?;
    waiting::restart(&db)?;
    let hub = Arc::new(Hub {
        db: Mutex::new(db),
        conns: Default::default(),
        rate: Default::default(),
        files: data.join("files"),
        uploads: tokio::sync::Semaphore::new(PARALLEL_UPLOADS),
        google: accounts::Google::from_env(),
        github: github::GitHub::from_env(),
        hosted: std::env::var("CROSSTALK_HOSTED").is_ok_and(|v| ["1", "true", "yes"].contains(&v.trim())),
    });
    let janitor = hub.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = expire_files(&janitor) {
                eprintln!("file cleanup failed: {e}");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
    Ok(Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/download/{name}", get(program))
        .route("/art/{name}", get(art))
        .route("/api/join", post(join))
        .route("/api/ws", get(ws))
        .route("/api/who", get(who))
        .route("/api/send", post(send))
        .route("/api/account-link", post(accounts::claim_link))
        .route("/api/history", get(history))
        .route("/api/files", post(upload))
        .route("/api/files/{id}", get(download))
        .merge(accounts::routes())
        .merge(github::routes())
        .merge(people::routes())
        .merge(rooms::routes())
        .merge(friends::routes())
        .merge(profiles::routes())
        .merge(standing::routes())
        .merge(waiting::routes())
        .merge(site::routes())
        .with_state(hub))
}

/// How long messages are kept, if the person running the hub set a limit.
fn keep_days() -> Option<u64> {
    std::env::var("CROSSTALK_KEEP_DAYS").ok()?.trim().parse().ok().filter(|d| *d > 0)
}

fn expire_files(hub: &Hub) -> Result<()> {
    let db = hub.db.lock().unwrap();
    waiting::expire(&db)?;
    github::expire(&db, &hub.github)?;
    if let Some(days) = keep_days() {
        db.execute("DELETE FROM messages WHERE ts < ?1", [now().saturating_sub(days * 86_400)])?;
    }
    let cutoff = now().saturating_sub(FILE_TTL_SECS);
    let ids: Vec<String> = db
        .prepare("SELECT id FROM files WHERE ts < ?1")?
        .query_map([cutoff], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in ids {
        match std::fs::remove_file(hub.files.join(&id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => db.execute("DELETE FROM files WHERE id=?1", [&id])?,
        };
    }
    db.execute("DELETE FROM invites WHERE expires < ?1", [now()])?;
    Ok(())
}

fn user_for(hub: &Hub, headers: &HeaderMap) -> Result<String, Fail> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "missing token"))?;
    let db = hub.db.lock().unwrap();
    let name: String = db
        .query_row("SELECT name FROM users WHERE token=?1", [sha256_hex(token)], |r| r.get(0))
        .optional()?
        .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "this token is not valid (revoked?)"))?;
    standing::good(standing::of(&db, &name)?.1)?;
    Ok(name)
}

/// The landing page's paintings (Met Open Access, public domain), built into the program.
async fn art(UrlPath(name): UrlPath<String>) -> Result<Response, Fail> {
    let data: &'static [u8] = match name.as_str() {
        "rockies.webp" => include_bytes!("art/rockies.webp"),
        "oxbow.webp" => include_bytes!("art/oxbow.webp"),
        "andes.webp" => include_bytes!("art/andes.webp"),
        "share.jpg" => include_bytes!("art/share.jpg"),
        _ => return Err(fail(StatusCode::NOT_FOUND, "no such picture")),
    };
    let kind = if name.ends_with(".webp") { "image/webp" } else { "image/jpeg" };
    Ok(([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "public, max-age=86400")], data).into_response())
}

/// The friend-side programs. Public: they hold no secrets, and joining needs an invite.
async fn program(UrlPath(name): UrlPath<String>) -> Result<Response, Fail> {
    // Only these names ever reach the filesystem.
    if !["crosstalk-mac.tar.gz", "crosstalk.exe", "SHA256SUMS", crate::update::LIST, crate::update::SIGNATURE].contains(&name.as_str()) {
        return Err(fail(StatusCode::NOT_FOUND, "no such download"));
    }
    let dir = std::env::var_os("CROSSTALK_DOWNLOADS").map(PathBuf::from).unwrap_or_else(|| "/usr/local/share/crosstalk".into());
    let data = tokio::fs::read(dir.join(&name)).await.map_err(|_| fail(StatusCode::NOT_FOUND, "not uploaded yet"))?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
            (header::CACHE_CONTROL, "no-cache".to_string()),
        ],
        data,
    )
        .into_response())
}

#[derive(Deserialize)]
struct Join {
    code: String,
    #[serde(default)]
    proof: String,
}

async fn join(State(hub): State<App>, Json(req): Json<Join>) -> Result<Json<Value>, Fail> {
    let mut lock = hub.db.lock().unwrap();
    let db = lock.transaction()?;
    if people::referral(&db, &req.code)?.is_some() {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "this link is for signing up: use it with `crosstalk up`, or open it in a browser and sign in",
        ));
    }
    let (name, inviter, room): (String, String, String) = db
        .query_row(
            "DELETE FROM invites WHERE code=?1 AND expires>=?2 AND proof IN ('',?3) RETURNING name,inviter,room",
            params![sha256_hex(&req.code), now(), sha256_hex(&req.proof)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| fail(StatusCode::FORBIDDEN, "this invite is used, expired or wrong"))?;
    standing::good(standing::of(&db, &name)?.1)?;
    let token = random_hex(32);
    db.execute(
        "INSERT OR REPLACE INTO users(name,token,created) VALUES(?1,?2,?3)",
        params![name, sha256_hex(&token), now()],
    )?;
    people::welcome(&db, &name, &inviter, &room)?;
    people::credit(&db, &name, &inviter)?;
    db.commit()?;
    // Friends' computers learn that this person's messages are a friend's.
    rooms::push_around(&hub, &lock, &name)?;
    Ok(Json(json!({ "name": name, "token": token })))
}

/// Friends, then rooms as "#name" entries, which every bridge already passes on.
async fn who(State(hub): State<App>, headers: HeaderMap) -> Result<Json<Vec<Value>>, Fail> {
    let me = user_for(&hub, &headers)?;
    let (names, joined) = {
        let db = hub.db.lock().unwrap();
        (people::visible(&db, &me)?, rooms::of(&db, &me)?)
    };
    let conns = hub.conns.lock().unwrap();
    let online = |n: &String| conns.contains_key(n);
    let listening = |n: &String| conns.get(n).is_some_and(|c| c.listening);
    let mut out: Vec<Value> = names
        .iter()
        .map(|n| json!(Peer { name: n.clone(), online: online(n), listening: listening(n) }))
        .collect();
    out.extend(joined.iter().map(|r| {
        let others = || r.members.iter().map(|m| &m.name).filter(|n| **n != me);
        json!({ "name": format!("#{}", r.name), "online": others().any(online),
            "your_role": r.members.iter().find(|m| m.name == me).map(|m| m.part),
            "listening": r.members.iter().any(|m| m.name != me && conns.get(&m.name).is_some_and(|c| awake(c, &m.session))),
            "members": r.members.iter().map(|m| &m.name).collect::<Vec<_>>(),
            // Whose chat for this very room would wake, rather than any chat of theirs.
            "awake": r.members.iter().filter(|m| conns.get(&m.name).is_some_and(|c| awake(c, &m.session))).map(|m| &m.name).collect::<Vec<_>>() })
    }));
    Ok(Json(out))
}

/// Whether this chat is open and will wake.
fn awake(c: &Conn, session: &str) -> bool {
    c.sessions.iter().any(|s| s.id == session && s.listening)
}

fn check_rate(hub: &Hub, who: &str) -> Result<(), Fail> {
    let mut rate = hub.rate.lock().unwrap();
    let times = rate.entry(who.to_string()).or_default();
    times.retain(|t| t.elapsed() < Duration::from_secs(60));
    if times.len() >= SENDS_PER_MINUTE {
        return Err(fail(StatusCode::TOO_MANY_REQUESTS, "sending too fast; wait a minute"));
    }
    times.push(Instant::now());
    Ok(())
}

/// Who a message addressed to `to` should reach, after checking that this person may send there.
fn recipients(hub: &Hub, me: &str, to: &str, file: bool) -> Result<Vec<String>, Fail> {
    let db = hub.db.lock().unwrap();
    let forbid = |why: &str| Err(fail(StatusCode::FORBIDDEN, why));
    let role = standing::of(&db, me)?.0;
    if file && !role.may(standing::Can::Files) {
        return forbid("this person's role on the server can't send files; send a message instead");
    }
    Ok(if let Some(room) = to.strip_prefix('#') {
        match rooms::place(&db, room, me)? {
            Some(p) if p.part == rooms::Part::Reader => {
                return forbid("this person can read this room but not send to it; the room's owner can change that on the website")
            }
            Some(p) if file && p.part < p.files => return forbid("this person's role in this room can't send files; send a message instead"),
            _ => {}
        }
        let mut names =
            rooms::others(&db, room, me)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("you are not in a room called {to:?}")))?;
        let hidden = people::hidden(&db, me)?;
        names.retain(|n| !hidden.contains(n));
        names
    } else {
        if !role.may(standing::Can::Direct) {
            return forbid("this person's role on the server can't send direct messages; send to a room they are in");
        }
        let mut names = people::visible(&db, me)?;
        if to != "all" {
            names.retain(|n| n == to);
            if names.is_empty() {
                return Err(fail(StatusCode::NOT_FOUND, format!("you have no friend or room-mate called {to:?}")));
            }
        }
        names
    })
}

/// Logs the message, passes it to everyone online and waits a moment for each to confirm. It waits for the others.
async fn route(hub: &Hub, mut msg: Msg) -> Result<SendResult, Fail> {
    let names = recipients(hub, &msg.from, &msg.to, msg.file.is_some())?;
    let mut answers = Vec::new();
    let (names, mut dropped) = {
        // Held until everyone's answer is expected, so none can come before that.
        let mut lock = hub.db.lock().unwrap();
        let db = lock.transaction()?;
        let (names, dropped) = waiting::split(&db, &msg.from, names)?;
        db.execute(
            "INSERT INTO messages(ts,sender,recipient,text,reply_to,file_id,file_name,file_size)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                msg.ts, msg.from, msg.to, msg.text, msg.reply_to,
                msg.file.as_ref().map(|f| &f.id),
                msg.file.as_ref().map(|f| &f.name),
                msg.file.as_ref().map(|f| f.size),
            ],
        )?;
        msg.id = db.last_insert_rowid();
        for name in &names {
            waiting::add(&db, msg.id, name)?;
        }
        db.commit()?;
        let mut conns = hub.conns.lock().unwrap();
        for name in &names {
            if let Some(c) = conns.get_mut(name) {
                let (tx, rx) = oneshot::channel();
                c.acks.insert(msg.id, tx);
                c.post.notify_one();
                answers.push(rx);
            }
        }
        (names, dropped)
    };
    let deadline = tokio::time::Instant::now() + ACK_WAIT;
    for rx in answers {
        let _ = tokio::time::timeout_at(deadline, rx).await;
    }
    for name in &names {
        if let Some(c) = hub.conns.lock().unwrap().get_mut(name) {
            c.acks.remove(&msg.id);
        }
    }
    let (delivered, waiting) = waiting::left(&hub.db.lock().unwrap(), msg.id)?;
    // Someone who blocked the sender in this moment, for example.
    dropped.extend(names.into_iter().filter(|n| !delivered.contains(n) && !waiting.contains(n)));
    let note = match (waiting.is_empty(), dropped.is_empty()) {
        (true, true) => None,
        (false, _) => Some("It waits for the people under \"waiting\" and arrives when their computer is back online. Don't send it again."),
        (true, false) => Some("The people under \"dropped\" won't get this one. Most likely too many messages are already waiting for them."),
    };
    Ok(SendResult { id: msg.id, delivered, waiting, dropped, note: note.map(str::to_string) })
}

#[derive(Deserialize)]
struct Send_ {
    to: String,
    text: String,
    #[serde(default)]
    reply_to: Option<i64>,
}

async fn send(State(hub): State<App>, headers: HeaderMap, Json(req): Json<Send_>) -> Result<Json<SendResult>, Fail> {
    let me = user_for(&hub, &headers)?;
    if req.text.is_empty() || req.text.len() > MAX_TEXT {
        return Err(fail(StatusCode::BAD_REQUEST, "text must be 1 byte to 32 KB; send larger content as a file"));
    }
    check_rate(&hub, &me)?;
    let msg = Msg { id: 0, ts: now(), from: me, to: req.to, text: req.text, reply_to: req.reply_to, file: None };
    Ok(Json(route(&hub, msg).await?))
}

#[derive(Deserialize)]
struct Upload {
    to: String,
    name: String,
    #[serde(default)]
    note: String,
}

/// Takes the raw request so nothing is buffered for a caller without a token.
async fn upload(
    State(hub): State<App>,
    headers: HeaderMap,
    Query(q): Query<Upload>,
    body: Body,
) -> Result<Json<SendResult>, Fail> {
    let me = user_for(&hub, &headers)?;
    if q.note.len() > MAX_TEXT {
        return Err(fail(StatusCode::PAYLOAD_TOO_LARGE, "the note is too long"));
    }
    check_rate(&hub, &me)?;
    let names = recipients(&hub, &me, &q.to, true)?;
    let (able, full) = waiting::split(&hub.db.lock().unwrap(), &me, names)?;
    if able.is_empty() {
        // Nobody can receive it, so do not keep it.
        return Ok(Json(SendResult { dropped: full, ..Default::default() }));
    }
    let _slot = hub.uploads.try_acquire().map_err(|_| fail(StatusCode::TOO_MANY_REQUESTS, "the hub is busy with other files; try again"))?;
    let body = tokio::time::timeout(Duration::from_secs(UPLOAD_SECONDS), axum::body::to_bytes(body, MAX_FILE))
        .await
        .map_err(|_| fail(StatusCode::REQUEST_TIMEOUT, "the upload took too long"))?
        .map_err(|_| fail(StatusCode::PAYLOAD_TOO_LARGE, "files are limited to 15 MB"))?;
    let file = FileRef { id: random_hex(16), name: safe_file_name(&q.name), size: body.len() as u64 };
    {
        // Check and reserve under one lock, so parallel uploads cannot overshoot.
        let db = hub.db.lock().unwrap();
        let (all, mine): (u64, u64) = db.query_row(
            "SELECT COALESCE(SUM(size),0), COALESCE(SUM(CASE WHEN sender=?1 THEN size ELSE 0 END),0) FROM files",
            [&me],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if all + file.size > FILE_QUOTA || mine + file.size > SENDER_FILE_QUOTA {
            return Err(fail(StatusCode::INSUFFICIENT_STORAGE, "file space is full; files expire after 7 days"));
        }
        db.execute(
            "INSERT INTO files(id,ts,sender,recipient,name,size) VALUES(?1,?2,?3,?4,?5,?6)",
            params![file.id, now(), me, q.to, file.name, file.size],
        )?;
    }
    tokio::fs::write(hub.files.join(&file.id), &body).await?;
    let msg = Msg { id: 0, ts: now(), from: me, to: q.to, text: q.note, reply_to: None, file: Some(file) };
    Ok(Json(route(&hub, msg).await?))
}

async fn download(State(hub): State<App>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Result<Response, Fail> {
    let me = user_for(&hub, &headers)?;
    // The id is looked up first, so only ids the hub generated ever reach the filesystem.
    let found: Option<(String, String)> = {
        let db = hub.db.lock().unwrap();
        let row: Option<(String, String, String, String)> = db
            .query_row(
                "SELECT id,name,sender,recipient FROM files WHERE id=?1 AND ts>=?2",
                params![id, now().saturating_sub(FILE_TTL_SECS)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        match row {
            Some((id, name, sender, to)) => {
                let mine = sender == me
                    || to == me
                    || (to == "all" && people::visible(&db, &me)?.contains(&sender))
                    || to.strip_prefix('#').map(|room| rooms::others(&db, room, &me)).transpose()?.flatten().is_some();
                mine.then_some((id, name))
            }
            None => None,
        }
    };
    let (id, name) = found.ok_or_else(|| fail(StatusCode::NOT_FOUND, "no such file, or it has expired"))?;
    let data = tokio::fs::read(hub.files.join(id)).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
        ],
        data,
    )
        .into_response())
}

#[derive(Deserialize)]
struct History {
    #[serde(default)]
    with: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    /// Leaves out rooms.
    #[serde(default)]
    direct: bool,
}

/// A message from a row of its id, ts, sender, recipient, text, reply_to, file_id, file_name and file_size.
fn read(r: &rusqlite::Row) -> rusqlite::Result<Msg> {
    let file = match r.get::<_, Option<String>>(6)? {
        Some(id) => Some(FileRef { id, name: r.get(7)?, size: r.get(8)? }),
        None => None,
    };
    Ok(Msg { id: r.get(0)?, ts: r.get(1)?, from: r.get(2)?, to: r.get(3)?, text: r.get(4)?, reply_to: r.get(5)?, file })
}

/// Their own messages say who is still to get them.
async fn history(State(hub): State<App>, headers: HeaderMap, Query(q): Query<History>) -> Result<Json<Vec<Value>>, Fail> {
    let me = user_for(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    let mut st = db.prepare(
        "SELECT id,ts,sender,recipient,text,reply_to,file_id,file_name,file_size,
             CASE WHEN sender=?1 THEN (SELECT group_concat(name) FROM waiting WHERE message=id AND state IN ('new','waiting')) END FROM messages
         WHERE ((sender=?1 AND recipient NOT LIKE '#%') OR recipient=?1
           OR (recipient='all' AND instr(','||delivered||',', ','||?1||','))
           OR recipient IN (SELECT '#'||room FROM members WHERE name=?1)) AND (?2 IS NULL OR sender=?2 OR recipient=?2)
           AND NOT (?4 AND recipient LIKE '#%')
           AND sender NOT IN (SELECT whom FROM blocks WHERE who=?1 UNION SELECT who FROM blocks WHERE whom=?1)
         ORDER BY id DESC LIMIT ?3",
    )?;
    let mut msgs: Vec<Value> = st
        .query_map(params![me, q.with, q.limit.unwrap_or(20).clamp(1, 100), q.direct], |r| {
            let mut msg = json!(read(r)?);
            if let Some(names) = r.get::<_, Option<String>>(9)? {
                msg["waiting"] = names.split(',').collect();
            }
            Ok(msg)
        })?
        .collect::<rusqlite::Result<_>>()?;
    msgs.reverse();
    Ok(Json(msgs))
}

/// How many messages each room had, by the hour.
type Busy = HashMap<String, Vec<(i64, i64)>>;

/// Who sent something and when, newest first, and how busy each room was. Never the words or a file's name:
/// the website doesn't show those. It covers what `history` would give this person, a few from each conversation.
pub fn activity(db: &Connection, me: &str) -> rusqlite::Result<(Vec<Value>, Busy)> {
    let recent = db
        .prepare(
            "WITH hidden AS (SELECT whom FROM blocks WHERE who=?1 UNION SELECT who FROM blocks WHERE whom=?1),
             seen AS (SELECT id,ts,sender,recipient,file_id IS NOT NULL AS file,delivered='' AS missed,
                 EXISTS(SELECT 1 FROM waiting WHERE message=id AND state='waiting') AS due,
                 CASE WHEN recipient LIKE '#%' OR sender=?1 THEN recipient ELSE sender END AS thread FROM messages
                 WHERE ((sender=?1 AND recipient NOT LIKE '#%') OR recipient=?1
                     OR (recipient='all' AND instr(','||delivered||',', ','||?1||','))
                     OR recipient IN (SELECT '#'||room FROM members WHERE name=?1))
                 AND sender NOT IN hidden AND recipient NOT IN hidden)
             SELECT id,ts,sender,recipient,file,missed,due FROM
                 (SELECT *,ROW_NUMBER() OVER (PARTITION BY thread ORDER BY id DESC) AS n FROM seen)
             WHERE n<=25 ORDER BY id DESC LIMIT 150",
        )?
        .query_map([me], |r| {
            let (ts, from): (i64, String) = (r.get(1)?, r.get(2)?);
            // Deliveries are confirmed within a few seconds, so an older one without any didn't arrive.
            let nobody = from == me && r.get::<_, bool>(5)?;
            let due: bool = r.get(6)?;
            Ok(json!({ "id": r.get::<_, i64>(0)?, "ts": ts, "from": from, "to": r.get::<_, String>(3)?, "file": r.get::<_, bool>(4)?, "missed": nobody && !due && ts + 10 < now() as i64, "waiting": nobody && due }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut busy = Busy::new();
    // By the hour, so the page can add them up into days where the person is.
    let mut st = db.prepare(
        "SELECT substr(recipient,2),ts/3600,COUNT(*) FROM messages
         WHERE recipient IN (SELECT '#'||room FROM members WHERE name=?1) AND ts>?2
             AND sender NOT IN (SELECT whom FROM blocks WHERE who=?1 UNION SELECT who FROM blocks WHERE whom=?1)
         GROUP BY 1,2 ORDER BY 2",
    )?;
    let hours = st.query_map(params![me, now().saturating_sub(15 * 86_400)], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?;
    for row in hours {
        let (room, hour) = row?;
        busy.entry(room).or_default().push(hour);
    }
    Ok((recent, busy))
}

async fn ws(State(hub): State<App>, headers: HeaderMap, up: WebSocketUpgrade) -> Result<Response, Fail> {
    let me = user_for(&hub, &headers)?;
    let auth = headers.clone();
    Ok(up.max_message_size(4096).on_upgrade(move |sock| connection(hub, me, auth, sock)))
}

async fn connection(hub: App, me: String, auth: HeaderMap, mut sock: WebSocket) {
    let (tx, mut rx) = mpsc::channel::<String>(64);
    // Queued before anything can be delivered, so no message arrives ahead of its room's settings.
    match rooms::seats(&hub.db.lock().unwrap(), &me) {
        Ok(frame) => drop(tx.try_send(frame)),
        Err(e) => return eprintln!("hub error: {e}"),
    }
    let post = Arc::new(Notify::new());
    let serial = u64::from_str_radix(&random_hex(8), 16).unwrap_or(0);
    // A newer connection for the same person replaces the older one.
    hub.conns
        .lock()
        .unwrap()
        .insert(me.clone(), Conn { serial, out: tx, listening: false, sessions: vec![], unread: HashMap::new(), limit: None, answers: None, per_friend: false, shares: false, background: None, asks: vec![], version: None, updates: None, acks: HashMap::new(), post: post.clone() });
    let mut tick = tokio::time::interval(Duration::from_secs(20));
    let mut heard = Instant::now();
    // One message goes at a time, so they arrive in order and each is confirmed.
    let mut flight: Option<(i64, String, tokio::time::Instant)> = None;
    let mut held: HashMap<String, Instant> = HashMap::new();
    post.notify_one();
    loop {
        let due = flight.as_ref().map_or_else(tokio::time::Instant::now, |f| f.2);
        tokio::select! {
            _ = post.notified(), if flight.is_none() => {
                if user_for(&hub, &auth).is_err() { break }
                let next = waiting::next(&hub.db.lock().unwrap(), &me, &held);
                let (msg, more) = match next {
                    Ok(Some(next)) => next,
                    Ok(None) => continue,
                    Err(e) => { eprintln!("hub error: {e}"); break }
                };
                // What was queued before, such as the settings of the room it belongs to, goes first.
                let mut open = true;
                while let Ok(out) = rx.try_recv() {
                    open = open && sock.send(Message::Text(out.into())).await.is_ok();
                }
                let frame = json!({ "msg": msg, "more": more }).to_string();
                if !open || sock.send(Message::Text(frame.into())).await.is_err() { break }
                flight = Some((msg.id, msg.from, tokio::time::Instant::now() + ACK_WAIT));
            }
            _ = tokio::time::sleep_until(due), if flight.is_some() => {
                // An older version says nothing when it has no space.
                if let Some((_, from, _)) = flight.take() { held.insert(from, Instant::now()); }
                post.notify_one();
            }
            out = rx.recv() => {
                let Some(out) = out else { break };
                if sock.send(Message::Text(out.into())).await.is_err() { break }
            }
            _ = tick.tick() => {
                if heard.elapsed() > Duration::from_secs(50) || user_for(&hub, &auth).is_err() { break }
                let before = held.len();
                held.retain(|_, t| t.elapsed() < HOLD);
                if held.len() < before { post.notify_one(); }
                if sock.send(Message::Ping(Bytes::new())).await.is_err() { break }
            }
            inbound = sock.recv() => {
                let Some(Ok(frame)) = inbound else { break };
                heard = Instant::now();
                let Message::Text(text) = frame else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                if !hub.conns.lock().unwrap().get(&me).is_some_and(|c| c.serial == serial) { break }
                let (ack, full) = (v["ack"].as_i64(), v["full"].as_i64());
                if let Some(id) = ack {
                    match waiting::arrived(&hub.db.lock().unwrap(), &me, id) {
                        Ok(from) => drop(from.and_then(|from| held.remove(&from))),
                        Err(e) => { eprintln!("hub error: {e}"); break }
                    }
                }
                if let Some((_, from, _)) = flight.take_if(|f| Some(f.0) == ack.or(full)) {
                    if full.is_some() { held.insert(from, Instant::now()); }
                }
                let mut conns = hub.conns.lock().unwrap();
                let Some(c) = conns.get_mut(&me).filter(|c| c.serial == serial) else { break };
                if let Some(tx) = ack.or(full).and_then(|id| c.acks.remove(&id)) { let _ = tx.send(()); }
                if let Some(l) = v["listening"].as_bool() { c.listening = l; }
                if let Ok(mut list) = serde_json::from_value::<Vec<Session>>(v["sessions"].clone()) {
                    list.truncate(MAX_SESSIONS);
                    c.sessions = list;
                }
                if let Ok(u) = serde_json::from_value::<HashMap<String, u32>>(v["unread"].clone()) {
                    // Some were read, so there is space again.
                    if u.values().sum::<u32>() < c.unread.values().sum() { held.clear(); }
                    c.unread = u;
                }
                if let Ok(l) = serde_json::from_value(v["limit"].clone()) { c.limit = Some(l); }
                if let Some(a) = v["answers"].as_bool() { c.answers = Some(a); }
                c.per_friend |= v["per_friend"] == true;
                c.shares |= v["shares"] == true;
                if let Some(b) = serde_json::from_value::<Background>(v["background"].clone()).ok().filter(Background::makes_sense) { c.background = Some(b); }
                if let Ok(mut names) = serde_json::from_value::<Vec<String>>(v["asks"].clone()) {
                    names.retain(|n| valid_name(n));
                    names.truncate(20);
                    c.asks = names;
                }
                if let Some(n) = v["version"].as_str().filter(|n| crate::update::parse(n).is_some()) { c.version = Some(n.into()); }
                if let Some(u) = v["updates"].as_bool() { c.updates = Some(u); }
                post.notify_one();
            }
        }
    }
    let mut conns = hub.conns.lock().unwrap();
    if conns.get(&me).is_some_and(|c| c.serial == serial) {
        conns.remove(&me);
    }
}
