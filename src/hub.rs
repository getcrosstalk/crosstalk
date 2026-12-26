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
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

const FILE_TTL_SECS: u64 = 7 * 24 * 3600;
const FILE_QUOTA: u64 = 2 * 1024 * 1024 * 1024;
const INVITE_TTL_SECS: u64 = 7 * 24 * 3600;
#[path = "accounts.rs"]
mod accounts;
#[path = "friends.rs"]
mod friends;
#[path = "people.rs"]
mod people;
#[path = "rooms.rs"]
mod rooms;
#[path = "site.rs"]
mod site;
#[path = "standing.rs"]
mod standing;

const SENDS_PER_MINUTE: usize = 60;
const SENDER_FILE_QUOTA: u64 = 300 * 1024 * 1024;
const PARALLEL_UPLOADS: usize = 3;
const UPLOAD_SECONDS: u64 = 90;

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
    acks: HashMap<i64, oneshot::Sender<()>>,
}

struct Hub {
    db: Mutex<Connection>,
    conns: Mutex<HashMap<String, Conn>>,
    rate: Mutex<HashMap<String, Vec<Instant>>>,
    files: PathBuf,
    uploads: tokio::sync::Semaphore,
    google: accounts::Google,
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
             recipient TEXT NOT NULL, name TEXT NOT NULL, size INTEGER NOT NULL);",
    )?;
    db.execute_batch(accounts::SCHEMA)?;
    db.execute_batch(rooms::SCHEMA)?;
    rooms::upgrade(&db)?;
    people::upgrade(&db)?;
    friends::upgrade(&db)?;
    standing::upgrade(&db)?;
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
    let mut out = format!("{:<25}{:<8}{:<11}{:<11}{}\n", "NAME", "ROLE", "STATE", "COMPUTER", "EMAIL");
    for p in standing::people(&open_db(data)?)? {
        let word = |k: &str| p[k].as_str().unwrap_or("").to_string();
        let state = if p["computer"] == false && p["account"] == false { "invited".into() } else { word("state") };
        out += &format!("{:<25}{:<8}{:<11}{:<11}{}\n", word("name"), word("role"), state, if p["computer"] == true { "yes" } else { "no" }, word("email"));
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
    let role = on_command_line(role, "member, admin, owner")?;
    standing::set_role(&db, name, role)?;
    Ok(standing::log(&db, SERVER, &format!("made {}", json!(role).as_str().unwrap_or("")), name)?)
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
            "joining" => rules.joining = on_command_line(to, "open, approval, admins, closed")?,
            "rooms" => rules.rooms = on_command_line(to, "member, admin, owner")?,
            "domains" => rules.domains = if to == "any" { vec![] } else { to.split(',').map(str::to_string).collect() },
            "everyone" => rules.everyone = match to { "on" => true, "off" => false, _ => bail!("everyone can be on or off") },
            _ => bail!("the rules are joining, domains, rooms and everyone"),
        }
        standing::set_rules(&db, rules)?;
        standing::log(&db, SERVER, "changed the rules", "")?;
        rules = standing::rules(&db)?;
    }
    let word = |v: Value| v.as_str().unwrap_or("").to_string();
    Ok(format!(
        "joining   {}\ndomains   {}\nrooms     {}\neveryone  {}",
        word(json!(rules.joining)),
        if rules.domains.is_empty() { "any".into() } else { rules.domains.join(",") },
        word(json!(rules.rooms)),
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
    let hub = Arc::new(Hub {
        db: Mutex::new(open_db(data)?),
        conns: Default::default(),
        rate: Default::default(),
        files: data.join("files"),
        uploads: tokio::sync::Semaphore::new(PARALLEL_UPLOADS),
        google: accounts::Google::from_env(),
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
        .merge(people::routes())
        .merge(rooms::routes())
        .merge(friends::routes())
        .merge(standing::routes())
        .merge(site::routes())
        .with_state(hub))
}

/// How long messages are kept, if the person running the hub set a limit.
fn keep_days() -> Option<u64> {
    std::env::var("CROSSTALK_KEEP_DAYS").ok()?.trim().parse().ok().filter(|d| *d > 0)
}

fn expire_files(hub: &Hub) -> Result<()> {
    let db = hub.db.lock().unwrap();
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
    if !["crosstalk-mac.tar.gz", "crosstalk.exe", "SHA256SUMS"].contains(&name.as_str()) {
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
}

async fn join(State(hub): State<App>, Json(req): Json<Join>) -> Result<Json<Value>, Fail> {
    let mut lock = hub.db.lock().unwrap();
    let db = lock.transaction()?;
    if people::referral(&db, &req.code)?.is_some() {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "this link is for signing up: the user opens it in a browser, signs in with Google and gets a setup prompt with their own invite",
        ));
    }
    let (name, inviter, room): (String, String, String) = db
        .query_row(
            "DELETE FROM invites WHERE code=?1 AND expires>=?2 RETURNING name,inviter,room",
            params![sha256_hex(&req.code), now()],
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

/// Who a message addressed to `to` should reach, split into online and offline.
fn recipients(hub: &Hub, me: &str, to: &str) -> Result<(Vec<String>, Vec<String>), Fail> {
    let db = hub.db.lock().unwrap();
    let targets: Vec<String> = if let Some(room) = to.strip_prefix('#') {
        let mut names =
            rooms::others(&db, room, me)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("you are not in a room called {to:?}")))?;
        let hidden = people::hidden(&db, me)?;
        names.retain(|n| !hidden.contains(n));
        names
    } else {
        let mut names = people::visible(&db, me)?;
        if to != "all" {
            names.retain(|n| n == to);
            if names.is_empty() {
                return Err(fail(StatusCode::NOT_FOUND, format!("you have no friend or room-mate called {to:?}")));
            }
        }
        names
    };
    drop(db);
    let conns = hub.conns.lock().unwrap();
    Ok(targets.into_iter().partition(|n| conns.contains_key(n)))
}

/// Logs the message, pushes it to online recipients and waits for each to confirm.
async fn route(hub: &Hub, mut msg: Msg) -> Result<SendResult, Fail> {
    let (online, mut dropped) = recipients(hub, &msg.from, &msg.to)?;
    {
        let db = hub.db.lock().unwrap();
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
    }
    let frame = serde_json::to_string(&json!({ "msg": msg }))?;
    let mut waiting = Vec::new();
    {
        let mut conns = hub.conns.lock().unwrap();
        for name in online {
            let (tx, rx) = oneshot::channel();
            match conns.get_mut(&name) {
                Some(c) if c.out.try_send(frame.clone()).is_ok() => {
                    c.acks.insert(msg.id, tx);
                    waiting.push((name, rx));
                }
                _ => dropped.push(name),
            }
        }
    }
    let mut delivered = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    for (name, rx) in waiting {
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(())) => delivered.push(name),
            _ => dropped.push(name),
        }
    }
    hub.db
        .lock()
        .unwrap()
        .execute("UPDATE messages SET delivered=?1 WHERE id=?2", params![delivered.join(","), msg.id])?;
    Ok(SendResult { id: msg.id, delivered, dropped })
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
    let (online, offline) = recipients(&hub, &me, &q.to)?;
    if online.is_empty() {
        // Nobody can receive it, so do not keep it.
        return Ok(Json(SendResult { id: 0, delivered: vec![], dropped: offline }));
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

async fn history(State(hub): State<App>, headers: HeaderMap, Query(q): Query<History>) -> Result<Json<Vec<Msg>>, Fail> {
    let me = user_for(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    let mut st = db.prepare(
        "SELECT id,ts,sender,recipient,text,reply_to,file_id,file_name,file_size FROM messages
         WHERE ((sender=?1 AND recipient NOT LIKE '#%') OR recipient=?1
           OR (recipient='all' AND instr(','||delivered||',', ','||?1||','))
           OR recipient IN (SELECT '#'||room FROM members WHERE name=?1)) AND (?2 IS NULL OR sender=?2 OR recipient=?2)
           AND NOT (?4 AND recipient LIKE '#%')
           AND sender NOT IN (SELECT whom FROM blocks WHERE who=?1 UNION SELECT who FROM blocks WHERE whom=?1)
         ORDER BY id DESC LIMIT ?3",
    )?;
    let mut msgs: Vec<Msg> = st
        .query_map(params![me, q.with, q.limit.unwrap_or(20).clamp(1, 100), q.direct], |r| {
            let file = match r.get::<_, Option<String>>(6)? {
                Some(id) => Some(FileRef { id, name: r.get(7)?, size: r.get(8)? }),
                None => None,
            };
            Ok(Msg { id: r.get(0)?, ts: r.get(1)?, from: r.get(2)?, to: r.get(3)?, text: r.get(4)?, reply_to: r.get(5)?, file })
        })?
        .collect::<rusqlite::Result<_>>()?;
    msgs.reverse();
    Ok(Json(msgs))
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
    let serial = u64::from_str_radix(&random_hex(8), 16).unwrap_or(0);
    // A newer connection for the same person replaces the older one.
    hub.conns
        .lock()
        .unwrap()
        .insert(me.clone(), Conn { serial, out: tx, listening: false, sessions: vec![], unread: HashMap::new(), limit: None, answers: None, per_friend: false, acks: HashMap::new() });
    let mut tick = tokio::time::interval(Duration::from_secs(20));
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(out) = out else { break };
                if sock.send(Message::Text(out.into())).await.is_err() { break }
            }
            _ = tick.tick() => {
                if heard.elapsed() > Duration::from_secs(50) || user_for(&hub, &auth).is_err() { break }
                if sock.send(Message::Ping(Bytes::new())).await.is_err() { break }
            }
            inbound = sock.recv() => {
                let Some(Ok(frame)) = inbound else { break };
                heard = Instant::now();
                let Message::Text(text) = frame else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                let mut conns = hub.conns.lock().unwrap();
                let Some(c) = conns.get_mut(&me).filter(|c| c.serial == serial) else { break };
                if let Some(id) = v["ack"].as_i64() {
                    if let Some(tx) = c.acks.remove(&id) { let _ = tx.send(()); }
                }
                if let Some(l) = v["listening"].as_bool() { c.listening = l; }
                if let Ok(mut list) = serde_json::from_value::<Vec<Session>>(v["sessions"].clone()) {
                    list.truncate(MAX_SESSIONS);
                    c.sessions = list;
                }
                if let Ok(u) = serde_json::from_value(v["unread"].clone()) { c.unread = u; }
                if let Ok(l) = serde_json::from_value(v["limit"].clone()) { c.limit = Some(l); }
                if let Some(a) = v["answers"].as_bool() { c.answers = Some(a); }
                c.per_friend |= v["per_friend"] == true;
            }
        }
    }
    let mut conns = hub.conns.lock().unwrap();
    if conns.get(&me).is_some_and(|c| c.serial == serial) {
        conns.remove(&me);
    }
}
