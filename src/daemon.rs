// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! The bridge: one per machine. Holds the hub connection, keeps the inbox and
//! serves the MCP server and hooks over a token-protected loopback API.

use crate::common::*;
use anyhow::{bail, Context, Result};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

const INBOX_CAP: usize = 400;
const INBOX_PER_SENDER: usize = 60;
/// How many messages it remembers having, so one sent again isn't shown twice.
const REMEMBERED: usize = 1000;
/// How long to hold a wake while more messages are on their way.
const SETTLE: Duration = Duration::from_secs(3);
const WAKES_PER_10_MIN: usize = 20;
const SENDS_PER_10_MIN: usize = 40;
/// Marks a message that should reach a busy agent. Travels in the text, so the hub needs no change.
pub const URGENT: &str = "[urgent] ";

#[derive(Serialize, Deserialize, Clone)]
struct Item {
    msg: Msg,
    /// Agent sessions already told about this message.
    #[serde(default)]
    announced: HashSet<String>,
    /// Sessions already interrupted about it.
    #[serde(default)]
    interrupted: HashSet<String>,
}

#[derive(Default)]
struct Inbox {
    items: VecDeque<Item>,
    /// Armed sessions, oldest first. Only the last one is woken; the others
    /// stay parked and take over if it goes away.
    watchers: Vec<(u64, String)>,
    next_watcher: u64,
    /// `wait` calls in progress, by session.
    waiting: Vec<(u64, String)>,
    /// Open sessions, whether idle or busy, for choosing one on the website.
    sessions: Vec<Open>,
    /// Choices made on the website, by room name.
    seats: HashMap<String, Seat>,
    friends: Friends,
    /// The latest messages received, read or not.
    had: VecDeque<String>,
    /// Set while the hub is passing on messages that waited, so together they wake one chat once.
    settling: Option<Instant>,
    /// How many of those have come so far.
    batch: usize,
    /// The last state sent to the hub.
    reported: String,
    wakes: VecDeque<Instant>,
    sends: VecDeque<Instant>,
}

/// What the hub says about people, kept for when it can't be reached.
#[derive(Serialize, Deserialize, Default)]
struct Friends {
    /// What each friend's direct messages may lead to. None from a hub too old to say.
    levels: Option<HashMap<String, Safeguard>>,
    /// Who is asking to be a friend.
    requests: Vec<String>,
}

struct Open {
    session: String,
    folder: String,
    since: u64,
    seen: Instant,
}

/// A session with no watcher is busy, or its window was closed without notice.
const BUSY_FOR: Duration = Duration::from_secs(15 * 60);

impl Inbox {
    /// How much longer to wait for the rest of a batch.
    fn settling(&self) -> Option<Duration> {
        self.settling.and_then(|t| SETTLE.checked_sub(t.elapsed())).filter(|d| !d.is_zero())
    }

    fn saw(&mut self, session: &str, folder: &str) {
        match self.sessions.iter_mut().find(|s| s.session == session) {
            Some(s) => s.seen = Instant::now(),
            None => self.sessions.push(Open {
                session: session.into(),
                folder: folder.chars().filter(|c| !c.is_control()).take(40).collect(),
                since: now(),
                seen: Instant::now(),
            }),
        }
    }
}

/// The room this session belongs to. A session is in one room or none.
fn room_of<'a>(seats: &'a HashMap<String, Seat>, session: &str) -> Option<&'a str> {
    let tag = session_tag(session);
    seats.iter().find(|(_, s)| s.session.as_deref() == Some(&tag)).map(|(room, _)| room.as_str())
}

/// A room's messages go to its own session only, and that session gets nothing
/// else. An unknown session (empty) counts as being in no room.
fn belongs(seats: &HashMap<String, Seat>, msg: &Msg, session: &str) -> bool {
    msg.to.strip_prefix('#') == room_of(seats, session)
}

/// Keeps a session's sending inside its room, and other sessions out of rooms.
fn may_send(b: &Bridge, session: &str, to: &str) -> Result<(), Fail> {
    let i = b.inbox.lock().unwrap();
    let why = match (room_of(&i.seats, session), to.strip_prefix('#')) {
        (mine, theirs) if mine == theirs => return Ok(()),
        (Some(mine), _) => format!("this chat belongs to the room #{mine} and can only send there. Tell your user to use another chat for {to:?}"),
        (None, _) => format!("this chat is not the one chosen for {to}. If your user wants this chat in that room, call `room` with action \"use\""),
    };
    Err(Fail(StatusCode::FORBIDDEN, why))
}

/// The strictest level among these messages, given as sender and recipient. A
/// room has one level. A direct message has its sender's, and someone who isn't
/// a friend can only chat. The computer's own limit comes on top.
fn level_for<'a>(me: &str, i: (&HashMap<String, Seat>, &Friends), msgs: impl Iterator<Item = (&'a str, &'a str)>) -> Safeguard {
    let (seats, friends) = i;
    msgs.map(|(from, to)| match (to.strip_prefix('#'), &friends.levels) {
        (Some(room), _) => seats.get(room).map(|s| s.level).unwrap_or_default(),
        (None, Some(levels)) if from != me => levels.get(from).copied().unwrap_or_default(),
        (None, _) => Safeguard::Full,
    })
    .min()
    .unwrap_or(Safeguard::Full)
}

struct Bridge {
    cfg: Config,
    fingerprint: String,
    http: reqwest::Client,
    key: String,
    inbox: Mutex<Inbox>,
    changed: watch::Sender<u64>,
    to_hub: Mutex<Option<mpsc::UnboundedSender<String>>>,
}

type App = Arc<Bridge>;

#[derive(Serialize, Deserialize)]
pub struct DaemonInfo {
    pub port: u16,
    pub key: String,
}

pub fn info_path() -> PathBuf {
    home().join("daemon.json")
}

fn seats_path() -> PathBuf {
    home().join("rooms.json")
}

fn friends_path() -> PathBuf {
    home().join("friends.json")
}

fn had_path() -> PathBuf {
    home().join("received.json")
}

fn inbox_path() -> PathBuf {
    home().join("inbox.json")
}

pub async fn run() -> Result<()> {
    let cfg = Config::load()?;
    create_private_dir(&home())?;
    // Only one bridge per home directory. The lock is released when the process exits.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home().join("daemon.lock"))?;
    // One that was just told to stop holds it a moment longer. One that still answers is
    // here to stay, and a spare must not take over from it when someone stops Crosstalk.
    let mut tries = 0;
    while lock.try_lock().is_err() {
        tries += 1;
        if tries > 30 || Local::running().await.is_some() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if tries > 0 && stop_marker().exists() {
        return Ok(());
    }

    let mut inbox = Inbox::default();
    if let Ok(raw) = std::fs::read(inbox_path()) {
        inbox.items = serde_json::from_slice(&raw).unwrap_or_default();
    }
    if let Ok(raw) = std::fs::read(had_path()) {
        inbox.had = serde_json::from_slice(&raw).unwrap_or_default();
    }
    if let Ok(raw) = std::fs::read(seats_path()) {
        inbox.seats = serde_json::from_slice(&raw).unwrap_or_default();
    }
    if let Ok(raw) = std::fs::read(friends_path()) {
        // Damaged counts as knowing nobody, so everyone can only chat until the hub says more.
        inbox.friends = serde_json::from_slice(&raw).unwrap_or(Friends { levels: Some(HashMap::new()), requests: vec![] });
    }
    let bridge = Arc::new(Bridge {
        fingerprint: fingerprint(&cfg),
        cfg,
        http: reqwest::Client::builder().timeout(Duration::from_secs(120)).build()?,
        key: random_hex(32),
        inbox: Mutex::new(inbox),
        changed: watch::channel(0).0,
        to_hub: Mutex::new(None),
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let info = DaemonInfo { port: listener.local_addr()?.port(), key: bridge.key.clone() };
    write_private(&info_path(), &serde_json::to_vec(&info)?)?;

    let (quit_tx, mut quit_rx) = mpsc::channel::<()>(1);
    let app = Router::new()
        .route("/status", get(status))
        .route("/who", get(who))
        .route("/history", get(history))
        .route("/send", post(send))
        .route("/send_file", post(send_file))
        .route("/get_file", post(get_file))
        .route("/inbox", post(take))
        .route("/watch", post(watch_route))
        .route("/urgent", post(urgent))
        .route("/open", post(open))
        .route("/manage", post(manage))
        .route("/unwatch", post(unwatch))
        .route(
            "/quit",
            post(move |State(b): State<App>, h: HeaderMap| async move {
                if authorised(&b, &h) {
                    let _ = quit_tx.send(()).await;
                }
                StatusCode::OK
            }),
        )
        .with_state(bridge.clone());

    tokio::spawn(hub_link(bridge));
    tokio::select! {
        r = axum::serve(listener, app) => r?,
        _ = quit_rx.recv() => tokio::time::sleep(Duration::from_millis(100)).await,
    }
    Ok(())
}

// ------------------------------------------------------------ hub connection

async fn hub_link(b: App) {
    let mut delay = 1;
    loop {
        let started = Instant::now();
        if let Err(e) = connect(&b).await {
            eprintln!("hub connection: {e:#}");
        }
        // A link that held for a while was healthy, however it ended.
        if started.elapsed() > Duration::from_secs(10) {
            delay = 1;
        }
        *b.to_hub.lock().unwrap() = None;
        tokio::time::sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(30);
    }
}

async fn connect(b: &App) -> Result<()> {
    let url = format!("{}/api/ws", b.cfg.hub.replacen("http", "ws", 1));
    let mut req = url.into_client_request()?;
    req.headers_mut().insert("authorization", format!("Bearer {}", b.cfg.token).parse()?);
    let (ws, _) = tokio::time::timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(req)).await??;
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel();
    *b.to_hub.lock().unwrap() = Some(tx);
    {
        let mut i = b.inbox.lock().unwrap();
        i.reported.clear();
        report(b, &mut i);
    }
    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(out) = out else { return Ok(()) };
                sink.send(Message::Text(String::into(out))).await?;
            }
            // The hub pings every 20 s, so silence means the link is dead.
            frame = tokio::time::timeout(Duration::from_secs(60), stream.next()) => {
                let Some(frame) = frame.context("hub went quiet")? else { return Ok(()) };
                // Pings arrive every 20 s, which also picks up sessions that went away.
                report(b, &mut b.inbox.lock().unwrap());
                match frame? {
                    Message::Text(text) => {
                        let v: Value = serde_json::from_str(&text)?;
                        // Before the rooms, whose report tells the hub it was applied.
                        if let Some(on) = v["answers"].as_bool() {
                            set_answers(on)?;
                        }
                        if let Ok(seats) = serde_json::from_value::<HashMap<String, Seat>>(v["rooms"].clone()) {
                            write_private(&seats_path(), &serde_json::to_vec(&seats)?)?;
                            // One unreadable level must not loosen the rest, so each stands alone.
                            let levels = v["friends"].as_object().map(|f| {
                                f.iter().map(|(n, l)| (n.clone(), serde_json::from_value(l.clone()).unwrap_or_default())).collect()
                            });
                            let requests: Vec<String> =
                                v["requests"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|n| valid_name(n)).map(str::to_string).collect();
                            let friends = Friends { levels, requests };
                            write_private(&friends_path(), &serde_json::to_vec(&friends)?)?;
                            let mut i = b.inbox.lock().unwrap();
                            let asking: Vec<String> = friends.requests.iter().filter(|n| !i.friends.requests.contains(n)).cloned().collect();
                            i.friends = friends;
                            // Unread messages of a room this person has left.
                            i.items.retain(|x| x.msg.to.strip_prefix('#').is_none_or(|room| seats.contains_key(room)));
                            let new: Vec<String> = seats
                                .iter()
                                .filter(|(room, s)| s.session.is_none() && valid_name(room) && !i.seats.contains_key(*room))
                                .map(|(room, _)| room.clone())
                                .collect();
                            i.seats = seats;
                            persist(&i)?;
                            report(b, &mut i);
                            drop(i);
                            b.changed.send_modify(|v| *v += 1);
                            for room in new {
                                notify(&format!("You are in the room {room}. Ask your AI to use it."));
                            }
                            for name in asking {
                                notify(&format!("{name} wants to be friends on Crosstalk. Answer on the website, or tell your AI."));
                            }
                        }
                        if let Ok(msg) = serde_json::from_value::<Msg>(v["msg"].clone()) {
                            let id = msg.id;
                            // Acknowledge only once it is safely on disk. The hub keeps
                            // one there is no space for and offers it again later.
                            let answer = if receive(b, msg, v["more"] == true)? { "ack" } else { "full" };
                            sink.send(Message::Text(json!({ answer: id }).to_string().into())).await?;
                        }
                    }
                    Message::Close(_) => return Ok(()),
                    _ => sink.flush().await?,
                }
            }
        }
    }
}

fn persist(inbox: &Inbox) -> Result<()> {
    write_private(&inbox_path(), &serde_json::to_vec(&inbox.items)?)
}

/// False if there is no room, so one sender cannot push out other people's messages.
/// With `more`, others follow at once.
fn receive(b: &App, msg: Msg, more: bool) -> Result<bool> {
    // Never trust a name that could smuggle text into a wake notice.
    if !valid_name(&msg.from) {
        bail!("hub sent an invalid sender name");
    }
    let from = msg.from.clone();
    // The time too, in case the hub's numbering ever starts again.
    let key = format!("{} {} {from}", msg.id, msg.ts);
    let batch;
    {
        let mut inbox = b.inbox.lock().unwrap();
        // The hub sends a message again if it never heard that it arrived.
        if inbox.had.contains(&key) || inbox.items.iter().any(|x| x.msg.id == msg.id && x.msg.ts == msg.ts && x.msg.from == from) {
            return Ok(true);
        }
        if inbox.items.len() >= INBOX_CAP || inbox.items.iter().filter(|x| x.msg.from == from).count() >= INBOX_PER_SENDER {
            // Nothing more comes for now, so what did come can wake a chat.
            inbox.settling = None;
            let batch = std::mem::take(&mut inbox.batch);
            drop(inbox);
            b.changed.send_modify(|v| *v += 1);
            if batch > 0 {
                notify(&format!("{batch} messages arrived"));
            }
            return Ok(false);
        }
        inbox.items.push_back(Item { msg, announced: HashSet::new(), interrupted: HashSet::new() });
        persist(&inbox)?;
        // After the message itself, so stopping in between can't lose it.
        inbox.had.push_back(key);
        while inbox.had.len() > REMEMBERED {
            inbox.had.pop_front();
        }
        write_private(&had_path(), &serde_json::to_vec(&inbox.had)?)?;
        inbox.settling = more.then(Instant::now);
        inbox.batch += 1;
        batch = inbox.batch;
        if !more {
            inbox.batch = 0;
        }
        report(b, &mut inbox);
    }
    b.changed.send_modify(|v| *v += 1);
    match batch {
        _ if more => {}
        1 => notify(&format!("Message from {from}")),
        n => notify(&format!("{n} messages arrived")),
    }
    Ok(true)
}

/// Desktop notification. Only fixed text and a validated name are ever passed in.
fn notify(body: &str) {
    if std::env::var_os("CROSSTALK_NO_NOTIFY").is_some() {
        return;
    }
    let mut cmd;
    if cfg!(target_os = "macos") {
        cmd = std::process::Command::new("osascript");
        cmd.args(["-e", "on run argv", "-e", "display notification (item 1 of argv) with title \"Crosstalk\"", "-e", "end run", body]);
    } else if cfg!(windows) {
        cmd = std::process::Command::new("powershell");
        cmd.env("CT_BODY", body).args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-Command",
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $n=New-Object System.Windows.Forms.NotifyIcon; \
             $n.Icon=[System.Drawing.SystemIcons]::Information; $n.Visible=$true; \
             $n.ShowBalloonTip(5000,'Crosstalk',$env:CT_BODY,'Info'); Start-Sleep 6; $n.Dispose()",
        ]);
    } else {
        cmd = std::process::Command::new("notify-send");
        cmd.args(["Crosstalk", body]);
    }
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || child.wait());
    }
}

/// Called with the inbox locked, so reports reach the hub in order.
fn report(b: &Bridge, i: &mut Inbox) {
    let Inbox { sessions, watchers, waiting, .. } = i;
    let armed = |s: &str| watchers.iter().chain(waiting.iter()).any(|(_, w)| w == s);
    sessions.retain(|s| armed(&s.session) || s.seen.elapsed() < BUSY_FOR);
    let list: Vec<Session> = sessions
        .iter()
        .rev()
        .take(MAX_SESSIONS)
        .map(|s| Session { id: session_tag(&s.session), folder: s.folder.clone(), since: s.since, listening: armed(&s.session) })
        .collect();
    // Unread messages by room, with direct ones under "".
    let mut unread: std::collections::BTreeMap<&str, usize> = Default::default();
    for x in &i.items {
        *unread.entry(x.msg.to.strip_prefix('#').unwrap_or("")).or_default() += 1;
    }
    let state = json!({
        "listening": !i.watchers.is_empty() || !i.waiting.is_empty(),
        "unread": unread,
        "sessions": list,
        // Read afresh, because `crosstalk safeguard` changes it while this runs.
        "limit": Config::load().map(|c| c.safeguard).unwrap_or_default(),
        "answers": answers(),
        "per_friend": true,
    })
    .to_string();
    if state == i.reported {
        return;
    }
    if let Some(tx) = b.to_hub.lock().unwrap().as_ref() {
        if tx.send(state.clone()).is_ok() {
            i.reported = state;
        }
    }
}

// ------------------------------------------------------------------ local API

struct Fail(StatusCode, String);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl<E: std::fmt::Display> From<E> for Fail {
    fn from(e: E) -> Self {
        Fail(StatusCode::BAD_GATEWAY, e.to_string())
    }
}

fn authorised(b: &Bridge, h: &HeaderMap) -> bool {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|k| sha256_hex(k) == sha256_hex(&b.key))
}

fn check(b: &Bridge, h: &HeaderMap) -> Result<(), Fail> {
    if authorised(b, h) {
        Ok(())
    } else {
        Err(Fail(StatusCode::UNAUTHORIZED, "bad local key".into()))
    }
}

/// Passes a hub reply through, turning hub errors into readable local ones.
async fn hub_json(req: reqwest::RequestBuilder, token: &str) -> Result<Value, Fail> {
    let res = req.bearer_auth(token).send().await.map_err(|e| Fail(StatusCode::BAD_GATEWAY, format!("cannot reach the hub: {e}")))?;
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let why = body["error"].as_str().map(str::to_string).unwrap_or_else(|| format!("hub returned {status}"));
        return Err(Fail(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY), why));
    }
    Ok(body)
}

async fn status(State(b): State<App>, h: HeaderMap) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let connected = b.to_hub.lock().unwrap().is_some();
    let unread = b.inbox.lock().unwrap().items.len();
    Ok(Json(json!({ "name": b.cfg.name, "hub": b.cfg.hub, "connected": connected, "unread": unread,
        "fingerprint": b.fingerprint })))
}

#[derive(Deserialize)]
struct WhoQ {
    /// Absent for the command line, which shows everything.
    session: Option<String>,
}

async fn who(State(b): State<App>, h: HeaderMap, Query(q): Query<WhoQ>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let mut people = hub_json(b.http.get(format!("{}/api/who", b.cfg.hub)), &b.cfg.token).await?;
    let Some(session) = q.session else { return Ok(Json(json!({ "you": b.cfg.name, "people": people }))) };
    let (room, waiting, requests) = {
        let i = b.inbox.lock().unwrap();
        let mut empty: Vec<String> = i.seats.iter().filter(|(_, s)| s.session.is_none()).map(|(r, _)| format!("#{r}")).collect();
        empty.sort();
        (room_of(&i.seats, &session).map(|r| format!("#{r}")), empty, i.friends.requests.clone())
    };
    let Some(list) = people.as_array_mut() else { return Ok(Json(people)) };
    let here = list.iter().find(|p| p["name"].as_str() == room.as_deref()).cloned();
    let members = here.as_ref().map(|r| r["members"].clone());
    // In a room, only the chat someone chose for that room can hear it.
    if let Some(awake) = here.as_ref().and_then(|r| r["awake"].as_array()) {
        for p in list.iter_mut() {
            p["listening"] = json!(awake.contains(&p["name"]));
        }
    }
    list.retain(|p| {
        let is_room = p["name"].as_str().is_some_and(|n| n.starts_with('#'));
        !is_room && (room.is_none() || members.as_ref().and_then(Value::as_array).is_some_and(|m| m.contains(&p["name"])))
    });
    Ok(Json(match room {
        Some(room) => json!({ "you": b.cfg.name, "room": room, "your_role": here.map(|r| r["your_role"].clone()), "people": people }),
        None => json!({ "you": b.cfg.name, "people": people, "rooms_without_a_chat": waiting,
            "friend_requests": requests }),
    }))
}

#[derive(Deserialize)]
struct HistoryQ {
    with: Option<String>,
    limit: Option<u32>,
    #[serde(default)]
    session: String,
}

async fn history(State(b): State<App>, h: HeaderMap, Query(q): Query<HistoryQ>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let mut query = vec![("limit", q.limit.unwrap_or(20).to_string())];
    let room = room_of(&b.inbox.lock().unwrap().seats, &q.session).map(|r| format!("#{r}"));
    match (&room, q.with) {
        (Some(room), _) => query.push(("with", room.clone())),
        (None, Some(w)) if w.starts_with('#') => {
            may_send(&b, &q.session, &w)?;
        }
        (None, w) => {
            query.push(("direct", "true".into()));
            query.extend(w.map(|w| ("with", w)));
        }
    }
    let req = b.http.get(format!("{}/api/history", b.cfg.hub)).query(&query);
    let msgs = hub_json(req, &b.cfg.token).await?;
    let who = msgs.as_array().into_iter().flatten().filter_map(|m| Some((m["from"].as_str()?, m["to"].as_str()?)));
    let i = b.inbox.lock().unwrap();
    let level = level_for(&b.cfg.name, (&i.seats, &i.friends), who);
    drop(i);
    Ok(Json(json!({ "messages": msgs, "level": level })))
}

fn limit_sends(b: &Bridge) -> Result<(), Fail> {
    let mut i = b.inbox.lock().unwrap();
    i.sends.retain(|t| t.elapsed() < Duration::from_secs(600));
    if i.sends.len() >= SENDS_PER_10_MIN {
        return Err(Fail(
            StatusCode::TOO_MANY_REQUESTS,
            "send limit reached (40 per 10 minutes, to stop AIs looping). Stop and tell your user.".into(),
        ));
    }
    i.sends.push_back(Instant::now());
    Ok(())
}

async fn send(State(b): State<App>, h: HeaderMap, Json(body): Json<Value>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    may_send(&b, body["session"].as_str().unwrap_or(""), body["to"].as_str().unwrap_or(""))?;
    limit_sends(&b)?;
    // The hub has no use for the session.
    let body = json!({ "to": body["to"], "text": body["text"], "reply_to": body["reply_to"] });
    let req = b.http.post(format!("{}/api/send", b.cfg.hub)).json(&body);
    Ok(Json(hub_json(req, &b.cfg.token).await?))
}

#[derive(Deserialize)]
struct SendFile {
    to: String,
    /// Absolute path, resolved by the MCP server.
    path: PathBuf,
    #[serde(default)]
    note: String,
    /// The project folder, so folders above it do not count against the file.
    root: PathBuf,
    #[serde(default)]
    session: String,
}

async fn send_file(State(b): State<App>, h: HeaderMap, Json(q): Json<SendFile>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    may_send(&b, &q.session, &q.to)?;
    // Checked on the resolved path, so a harmless-looking symlink cannot expose a secret.
    let real = q.path.canonicalize().map_err(|e| Fail(StatusCode::BAD_REQUEST, format!("cannot open the file: {e}")))?;
    let user_home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    let shown = [Some(q.root.clone()), user_home]
        .into_iter()
        .flatten()
        .filter_map(|base| base.canonicalize().ok())
        .find_map(|base| real.strip_prefix(base).ok())
        .map(without_worktree_prefix)
        .unwrap_or(&real);
    if looks_sensitive(shown) || real.starts_with(home().canonicalize().unwrap_or_else(|_| home())) {
        return Err(Fail(StatusCode::FORBIDDEN, "that looks like a secrets or settings file, so Crosstalk will not send it".into()));
    }
    let meta = std::fs::metadata(&real)?;
    if !meta.is_file() || meta.len() > MAX_FILE as u64 {
        return Err(Fail(StatusCode::BAD_REQUEST, "only regular files up to 15 MB can be sent".into()));
    }
    limit_sends(&b)?;
    let name = q.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let data = tokio::fs::read(&real).await?;
    let req = b
        .http
        .post(format!("{}/api/files", b.cfg.hub))
        .query(&[("to", q.to.as_str()), ("name", name.as_str()), ("note", q.note.as_str())])
        .body(data);
    Ok(Json(hub_json(req, &b.cfg.token).await?))
}

#[derive(Deserialize)]
struct GetFile {
    id: String,
    /// Folder to save into, chosen by the MCP server.
    dir: PathBuf,
}

async fn get_file(State(b): State<App>, h: HeaderMap, Json(q): Json<GetFile>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    if q.id.len() != 32 || !q.id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Fail(StatusCode::BAD_REQUEST, "that is not a file id".into()));
    }
    let res = b.http.get(format!("{}/api/files/{}", b.cfg.hub, q.id)).bearer_auth(&b.cfg.token).send().await?;
    if !res.status().is_success() {
        return Err(Fail(StatusCode::NOT_FOUND, "no such file, or it has expired".into()));
    }
    let name = res
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split("filename=\"").nth(1))
        .map(|v| v.trim_end_matches('"').to_string())
        .unwrap_or_default();
    let data = res.bytes().await?;
    if data.len() > MAX_FILE {
        return Err(Fail(StatusCode::BAD_GATEWAY, "the hub sent an oversized file".into()));
    }
    // A project could ship `crosstalk-inbox` as a symlink pointing somewhere else.
    if q.dir.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Fail(StatusCode::FORBIDDEN, "the download folder is a symlink".into()));
    }
    std::fs::create_dir_all(&q.dir)?;
    let path = q.dir.join(format!("{}-{}", &q.id[..8], safe_file_name(&name)));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| Fail(StatusCode::CONFLICT, format!("could not create {}: {e}", path.display())))?;
    std::io::Write::write_all(&mut out, &data)?;
    Ok(Json(json!({ "path": path, "size": data.len() })))
}

#[derive(Deserialize)]
struct Take {
    #[serde(default)]
    wait: u64,
    /// The session asking, or empty if unknown.
    #[serde(default)]
    session: String,
}

/// Counts a waiter or watcher for as long as the request lives, even if it is cancelled.
struct Presence(App, u64);

impl Presence {
    fn waiting(b: &App, session: &str) -> Self {
        let mut i = b.inbox.lock().unwrap();
        i.next_watcher += 1;
        let id = i.next_watcher;
        i.waiting.push((id, session.to_string()));
        report(b, &mut i);
        drop(i);
        Presence(b.clone(), id)
    }

    /// Arms a session as the newest watcher, replacing its own earlier one.
    fn watching(b: &App, session: &str, folder: &str) -> (Self, u64) {
        let mut i = b.inbox.lock().unwrap();
        i.saw(session, folder);
        i.next_watcher += 1;
        let id = i.next_watcher;
        i.watchers.retain(|(_, s)| s != session);
        i.watchers.push((id, session.to_string()));
        report(b, &mut i);
        drop(i);
        b.changed.send_modify(|v| *v += 1);
        (Presence(b.clone(), id), id)
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        {
            let mut i = self.0.inbox.lock().unwrap();
            i.waiting.retain(|(id, _)| *id != self.1);
            if let Some(at) = i.watchers.iter().position(|(w, _)| *w == self.1) {
                let (_, session) = i.watchers.remove(at);
                i.saw(&session, "");
            }
            report(&self.0, &mut i);
        }
        self.0.changed.send_modify(|v| *v += 1);
    }
}

/// What became of messages this chat sent to people who were offline. Told once, and only a nicety.
async fn news(b: &Bridge, session: &str) -> Value {
    let room = room_of(&b.inbox.lock().unwrap().seats, session).map(str::to_string);
    let req = b.http.post(format!("{}/api/news", b.cfg.hub)).timeout(Duration::from_secs(3)).json(&json!({ "room": room }));
    hub_json(req, &b.cfg.token).await.unwrap_or(Value::Null)
}

/// Reads and removes unread messages, optionally waiting for the first one.
async fn take(State(b): State<App>, h: HeaderMap, Json(q): Json<Take>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let mut changed = b.changed.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.wait.min(600));
    // Asked for before any message is taken out, so giving up on this can't lose one.
    let mut told = if q.wait == 0 { news(&b, &q.session).await } else { Value::Null };
    let _present = (q.wait > 0).then(|| Presence::waiting(&b, &q.session));
    loop {
        let settling = if q.wait > 0 { b.inbox.lock().unwrap().settling() } else { None };
        if let Some(rest) = settling {
            tokio::time::sleep(rest.min(Duration::from_millis(100))).await;
            continue;
        }
        let held = {
            let mut i = b.inbox.lock().unwrap();
            let Inbox { items, seats, friends, .. } = &mut *i;
            let (mine, held): (VecDeque<Item>, VecDeque<Item>) =
                items.drain(..).partition(|x| belongs(seats, &x.msg, &q.session));
            *items = held;
            if !mine.is_empty() {
                let level = level_for(&b.cfg.name, (seats, friends), mine.iter().map(|x| (x.msg.from.as_str(), x.msg.to.as_str())));
                persist(&i)?;
                report(&b, &mut i);
                let msgs: Vec<Msg> = mine.into_iter().map(|x| x.msg).collect();
                return Ok(Json(json!({ "messages": msgs, "level": level, "news": told })));
            }
            // A room's session is not told about anything outside its room.
            if room_of(&i.seats, &q.session).is_some() { 0 } else { i.items.len() }
        };
        if tokio::time::timeout_at(deadline, changed.changed()).await.is_err() {
            if q.wait > 0 {
                told = news(&b, &q.session).await;
            }
            return Ok(Json(json!({ "messages": [], "level": Safeguard::Full, "held": held, "news": told })));
        }
    }
}

#[derive(Deserialize)]
struct Busy {
    session: String,
    #[serde(default)]
    folder: String,
}

/// Returns at once: who has sent an urgent message this busy session has not been told about.
async fn urgent(State(b): State<App>, h: HeaderMap, Json(q): Json<Busy>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let mut i = b.inbox.lock().unwrap();
    i.saw(&q.session, &q.folder);
    i.wakes.retain(|t| t.elapsed() < Duration::from_secs(600));
    let mut senders: Vec<String> = Vec::new();
    if i.wakes.len() < WAKES_PER_10_MIN {
        let Inbox { items, seats, .. } = &mut *i;
        for item in items.iter_mut() {
            if !belongs(seats, &item.msg, &q.session) {
                continue;
            }
            if item.msg.text.starts_with(URGENT) && item.interrupted.insert(q.session.clone()) {
                // The idle wake should not repeat what this session has now heard.
                item.announced.insert(q.session.clone());
                if !senders.contains(&item.msg.from) {
                    senders.push(item.msg.from.clone());
                }
            }
        }
    }
    if !senders.is_empty() {
        i.wakes.push_back(Instant::now());
        persist(&i)?;
    }
    Ok(Json(json!({ "senders": senders })))
}

#[derive(Deserialize)]
struct Watch {
    session: String,
    #[serde(default)]
    folder: String,
    seconds: u64,
}

/// Blocks until there is news this session has not heard about. Returns only
/// sender names: message text reaches the agent through the inbox tool alone.
async fn watch_route(State(b): State<App>, h: HeaderMap, Json(q): Json<Watch>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let mut changed = b.changed.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.seconds.min(8 * 86_400));
    let (_present, mine) = Presence::watching(&b, &q.session, &q.folder);
    loop {
        let wait_for_limit = {
            let mut i = b.inbox.lock().unwrap();
            if !i.watchers.iter().any(|(w, _)| *w == mine) {
                return Ok(Json(json!({ "senders": [] })));
            }
            // Direct messages wake the newest session that is in no room.
            let room = room_of(&i.seats, &q.session).map(str::to_string);
            let turn = room.is_some()
                || i.watchers.iter().rfind(|(_, s)| room_of(&i.seats, s).is_none()).is_some_and(|(w, _)| *w == mine);
            // A `wait` call in progress will take the message itself.
            let turn = turn && !i.waiting.iter().any(|(_, s)| room_of(&i.seats, s) == room.as_deref());
            i.wakes.retain(|t| t.elapsed() < Duration::from_secs(600));
            let limited = i.wakes.len() >= WAKES_PER_10_MIN;
            let settling = i.settling();
            let for_me = |m: &Msg| m.to.strip_prefix('#') == room.as_deref();
            let news = turn && i.items.iter().any(|x| for_me(&x.msg) && !x.announced.contains(&q.session));
            if news && !limited && settling.is_none() {
                let mut senders: Vec<String> = Vec::new();
                for item in i.items.iter_mut() {
                    if !for_me(&item.msg) {
                        continue;
                    }
                    if item.announced.insert(q.session.clone()) && !senders.contains(&item.msg.from) {
                        senders.push(item.msg.from.clone());
                    }
                }
                i.wakes.push_back(Instant::now());
                persist(&i)?;
                return Ok(Json(json!({ "senders": senders })));
            }
            let limit = limited.then(|| i.wakes.front().map(|t| Duration::from_secs(600).saturating_sub(t.elapsed()))).flatten();
            limit.max(settling)
        };
        let wake_at = wait_for_limit.map(|d| tokio::time::Instant::now() + d).unwrap_or(deadline).min(deadline);
        let timed_out = tokio::time::timeout_at(wake_at, changed.changed()).await.is_err();
        if timed_out && tokio::time::Instant::now() >= deadline {
            return Ok(Json(json!({ "senders": [] })));
        }
    }
}

#[derive(Deserialize)]
struct Manage {
    /// What to change, as the end of a hub address.
    what: String,
    body: Value,
    #[serde(default)]
    session: String,
    #[serde(default)]
    folder: String,
    /// Give the room in `body` this chat.
    #[serde(default)]
    here: bool,
}

/// Rooms and people, changed by this person's AI. The hub decides what is
/// allowed, and takes no permission level from here.
async fn manage(State(b): State<App>, h: HeaderMap, Json(mut q): Json<Manage>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    const ALLOWED: [&str; 12] = [
        "rooms/create",
        "rooms/choose",
        "rooms/add",
        "rooms/remove",
        "rooms/close",
        "people/add",
        "people/block",
        "friends/request",
        "friends/accept",
        "friends/decline",
        "friends/cancel",
        "friends/remove",
    ];
    if !ALLOWED.contains(&q.what.as_str()) {
        return Err(Fail(StatusCode::BAD_REQUEST, "unknown change".into()));
    }
    if q.here {
        if q.session.is_empty() {
            return Err(Fail(StatusCode::CONFLICT, "Crosstalk can't tell which chat this is. Your user can choose it on the website".into()));
        }
        q.body["session"] = json!(session_tag(&q.session));
        let mut i = b.inbox.lock().unwrap();
        i.saw(&q.session, &q.folder);
        report(&b, &mut i);
    }
    // Leaving a room means removing yourself.
    if q.what == "rooms/remove" && q.body["name"].is_null() {
        q.body["name"] = json!(b.cfg.name);
    }
    let mut changed = b.changed.subscribe();
    let mut tries = 0;
    let done = loop {
        let req = b.http.post(format!("{}/api/{}", b.cfg.hub, q.what)).json(&q.body);
        match hub_json(req, &b.cfg.token).await {
            // The hub may not have heard about this chat yet.
            Err(Fail(StatusCode::GONE, _)) if tries < 10 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            other => break other?,
        }
    };
    if q.here {
        // The seat arrives on the other connection. Wait, so this chat can send straight away.
        let room = q.body["room"].as_str().unwrap_or("").to_string();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while room_of(&b.inbox.lock().unwrap().seats, &q.session) != Some(room.as_str()) {
            if tokio::time::timeout_at(deadline, changed.changed()).await.is_err() {
                return Err(Fail(StatusCode::GATEWAY_TIMEOUT, "the room is set, but this computer has not heard back yet; try again shortly".into()));
            }
        }
    }
    Ok(Json(done))
}

/// Agents without hooks say they are open this way, so a room can use them too.
async fn open(State(b): State<App>, h: HeaderMap, Json(q): Json<Busy>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let mut i = b.inbox.lock().unwrap();
    i.saw(&q.session, &q.folder);
    report(&b, &mut i);
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Unwatch {
    session: String,
}

/// A session ended: retire its watcher so it does not swallow the next wake.
async fn unwatch(State(b): State<App>, h: HeaderMap, Json(q): Json<Unwatch>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    {
        let mut i = b.inbox.lock().unwrap();
        i.watchers.retain(|(_, s)| *s != q.session);
        i.sessions.retain(|s| s.session != q.session);
        report(&b, &mut i);
    }
    b.changed.send_modify(|v| *v += 1);
    Ok(Json(json!({})))
}

// ------------------------------------------------------------------- clients

/// How the MCP server, hooks and CLI reach the bridge.
pub struct Local {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl Local {
    fn from_disk() -> Result<Self> {
        let info: DaemonInfo = serde_json::from_slice(&std::fs::read(info_path())?)?;
        Ok(Local {
            // Loopback must never go through a proxy.
            http: reqwest::Client::builder().no_proxy().build()?,
            base: format!("http://127.0.0.1:{}", info.port),
            key: info.key,
        })
    }

    async fn probe() -> Option<(Self, String)> {
        let local = Self::from_disk().ok()?;
        let res = local
            .http
            .get(format!("{}/status", local.base))
            .bearer_auth(&local.key)
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .ok()
            .filter(|r| r.status().is_success())?;
        let body: Value = res.json().await.ok()?;
        Some((local, body["fingerprint"].as_str().unwrap_or("").to_string()))
    }

    pub async fn running() -> Option<Self> {
        Self::probe().await.map(|(local, _)| local)
    }

    /// Connects to the bridge, starting it in the background if needed.
    pub async fn ensure() -> Result<Self> {
        let want = fingerprint(&Config::load()?);
        let _ = std::fs::remove_file(stop_marker());
        if let Some((l, have)) = Self::probe().await {
            if have == want {
                return Ok(l);
            }
            // Started by an older program or for a previous account.
            let _ = l.post("/quit", json!({})).await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        spawn_detached()?;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Some(l) = Self::running().await {
                return Ok(l);
            }
        }
        bail!("the bridge did not start; see {}", home().join("daemon.log").display())
    }

    async fn finish(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let res = req.bearer_auth(&self.key).send().await.context("the bridge is not responding")?;
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!("{}", body["error"].as_str().unwrap_or("the bridge returned an error"));
        }
        Ok(body)
    }

    pub async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.finish(self.http.get(format!("{}{path}", self.base)).query(query)).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.finish(self.http.post(format!("{}{path}", self.base)).json(&body)).await
    }
}

/// Windows hands every inheritable handle to a child, so without this the bridge
/// keeps its caller's output pipe open and whoever reads that pipe waits forever.
#[cfg(windows)]
fn keep_own_output() {
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    // Standard input, output and error; clears HANDLE_FLAG_INHERIT.
    for which in [-10i32, -11, -12] {
        // SAFETY: both calls accept any handle value and report failure by return code.
        unsafe { SetHandleInformation(GetStdHandle(which as u32), 1, 0) };
    }
}

fn spawn_detached() -> Result<()> {
    #[cfg(windows)]
    keep_own_output();
    create_private_dir(&home())?;
    let log = std::fs::File::create(home().join("daemon.log"))?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Do not let the long-lived bridge hold our caller's pipes open, which
        // would leave a hook or command waiting for them to close.
        #[link(name = "kernel32")]
        extern "system" {
            fn GetStdHandle(which: u32) -> *mut core::ffi::c_void;
            fn SetHandleInformation(handle: *mut core::ffi::c_void, mask: u32, flags: u32) -> i32;
        }
        for which in [-10i32, -11, -12] {
            // SAFETY: plain Win32 calls; an invalid handle only makes them fail.
            unsafe { SetHandleInformation(GetStdHandle(which as u32), 1, 0) };
        }
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP: a hidden console that
        // notification helpers share, so nothing flashes on screen.
        cmd.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    cmd.spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strictest_level_applies() {
        let seats = HashMap::from([("lab".to_string(), Seat { session: None, level: Safeguard::Edit })]);
        let friends = |levels: Option<&[(&str, Safeguard)]>| Friends {
            levels: levels.map(|l| l.iter().map(|(n, s)| (n.to_string(), *s)).collect()),
            requests: vec![],
        };
        let known = friends(Some(&[("ann", Safeguard::Full), ("bob", Safeguard::Read)]));
        let go = |f: &Friends, m: &[(&str, &str)]| level_for("me", (&seats, f), m.iter().copied());
        assert_eq!(go(&known, &[]), Safeguard::Full);
        assert_eq!(go(&known, &[("ann", "me")]), Safeguard::Full);
        assert_eq!(go(&known, &[("bob", "all")]), Safeguard::Read);
        assert_eq!(go(&known, &[("ann", "me"), ("bob", "me")]), Safeguard::Read);
        assert_eq!(go(&known, &[("stranger", "me")]), Safeguard::Chat, "not a friend");
        assert_eq!(go(&known, &[("me", "bob")]), Safeguard::Full, "this person's own words");
        // In a room the room's level counts, whoever is speaking.
        assert_eq!(go(&known, &[("stranger", "#lab")]), Safeguard::Edit);
        assert_eq!(go(&known, &[("ann", "#gone")]), Safeguard::Chat);
        assert_eq!(go(&friends(None), &[("bob", "me")]), Safeguard::Full, "an old hub sends no levels");
    }
}
