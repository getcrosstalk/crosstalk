// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! The bridge: one per machine. Holds the hub connection, keeps the inbox and
//! serves the MCP server and hooks over a token-protected loopback API.

use crate::{common::*, update};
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
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

#[path = "answer.rs"]
mod answer;
#[path = "talks.rs"]
mod talks;
#[cfg(feature = "hub")]
pub use answer::TOOLS as ANSWERERS;
use talks::{opens, thread, wakeable, PICK_UP};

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
    /// When it reached this computer, and when a session was last told.
    #[serde(default)]
    came: u64,
    #[serde(default)]
    told: u64,
}

impl Item {
    fn new(msg: Msg, came: u64) -> Self {
        Item { msg, announced: HashSet::new(), interrupted: HashSet::new(), came, told: 0 }
    }
}

#[derive(Default)]
struct Inbox {
    items: VecDeque<Item>,
    /// Armed sessions, oldest first.
    watchers: Vec<(u64, String)>,
    next_watcher: u64,
    /// `wait` calls in progress, by session, and who each is waiting for if it said.
    waiting: Vec<(u64, String, Option<String>)>,
    /// Open sessions, whether idle or busy, for choosing one on the website.
    sessions: Vec<Open>,
    /// Choices made on the website, by room name.
    seats: HashMap<String, Seat>,
    friends: Friends,
    /// The session that last took part in the conversation with each person.
    talks: HashMap<String, String>,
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
    background: answer::Background,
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

/// Keeps a session's sending inside its room, and other sessions out of rooms.
fn may_send(b: &Bridge, session: &str, to: &str) -> Result<(), Fail> {
    let i = b.inbox.lock().unwrap();
    if opens(&i.seats, session, to) {
        return Ok(());
    }
    let why = match room_of(&i.seats, session) {
        Some(mine) => format!("this chat belongs to the room #{mine} and can only send there. Tell your user to use another chat for {to:?}"),
        None => format!("this chat is not the one chosen for {to}. If your user wants this chat in that room, call `room` with action \"use\""),
    };
    Err(Fail(StatusCode::FORBIDDEN, why))
}

/// Remembers that this session is the one talking to someone.
fn talked(i: &mut Inbox, session: &str, to: &str) {
    if session.is_empty() || !valid_name(to) || i.talks.get(to).is_some_and(|s| s == session) {
        return;
    }
    i.talks.insert(to.into(), session.into());
    // Forgetting this only means that another chat may be told first.
    if let Err(e) = serde_json::to_vec(&i.talks).map_err(Into::into).and_then(|raw| write_private(&talks_path(), &raw)) {
        eprintln!("cannot save who is talking to whom: {e:#}");
    }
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
    /// Requests being answered, apart from idle chats.
    busy: AtomicUsize,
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

fn talks_path() -> PathBuf {
    home().join("talks.json")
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
    if let Ok(raw) = std::fs::read(talks_path()) {
        inbox.talks = serde_json::from_slice(&raw).unwrap_or_default();
    }
    if let Ok(raw) = std::fs::read(seats_path()) {
        inbox.seats = serde_json::from_slice(&raw).unwrap_or_default();
    }
    if let Ok(raw) = std::fs::read(friends_path()) {
        // Damaged counts as knowing nobody, so everyone can only chat until the hub says more.
        inbox.friends = serde_json::from_slice(&raw).unwrap_or(Friends { levels: Some(HashMap::new()), requests: vec![] });
    }
    answer::load(&mut inbox);
    let bridge = Arc::new(Bridge {
        fingerprint: fingerprint(&cfg),
        cfg,
        http: reqwest::Client::builder().timeout(Duration::from_secs(120)).build()?,
        key: random_hex(32),
        inbox: Mutex::new(inbox),
        changed: watch::channel(0).0,
        to_hub: Mutex::new(None),
        busy: AtomicUsize::new(0),
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let info = DaemonInfo { port: listener.local_addr()?.port(), key: bridge.key.clone() };
    write_private(&info_path(), &serde_json::to_vec(&info)?)?;

    let (quit_tx, mut quit_rx) = mpsc::channel::<Option<PathBuf>>(1);
    let restart = quit_tx.clone();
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
        .route("/turn", post(turn))
        .route("/relay", post(relay))
        .route(
            "/quit",
            post(move |State(b): State<App>, h: HeaderMap, Json(q): Json<Value>| async move {
                // Chats opened with 0.8 or older ask any other version to quit, each time they use it.
                if authorised(&b, &h) && (q["sure"] == true || stop_marker().exists()) {
                    let _ = quit_tx.send(None).await;
                }
                StatusCode::OK
            }),
        )
        .layer(axum::middleware::from_fn_with_state(bridge.clone(), counted))
        .with_state(bridge.clone());

    tokio::spawn(hub_link(bridge.clone()));
    tokio::spawn(answer::run(bridge.clone()));
    tokio::spawn(keep_current(bridge, restart));
    let next = tokio::select! {
        r = axum::serve(listener, app) => return Ok(r?),
        exe = quit_rx.recv() => exe.flatten(),
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The listener is closed by now, so the next bridge sees that this one is leaving.
    drop(lock);
    if let Some(exe) = next {
        become_new(&exe)?;
    }
    Ok(())
}

/// Hands over to the program that was just installed.
fn become_new(exe: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // The same process carries on as the new program, so whatever started it at login still knows it.
        bail!("cannot start the new version: {}", std::process::Command::new(exe).arg("daemon").exec());
    }
    #[cfg(not(unix))]
    spawn_detached(exe, &["daemon"], "daemon.log")
}

/// Counts what is being answered. A `watch` is a chat sitting idle, and a `relay` the Antigravity app
/// waiting for work. Both start again by themselves.
async fn counted(State(b): State<App>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    struct One(App);
    impl Drop for One {
        fn drop(&mut self) {
            self.0.busy.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _one = (!["/watch", "/relay"].contains(&req.uri().path())).then(|| {
        b.busy.fetch_add(1, Ordering::SeqCst);
        One(b.clone())
    });
    next.run(req).await
}

/// Looks for a new version now and then, and moves to it when no chat is in the middle of something.
async fn keep_current(b: App, restart: mpsc::Sender<Option<PathBuf>>) {
    if update::cannot().is_some() {
        return;
    }
    let mut first = true;
    loop {
        tokio::time::sleep(update::pause(first)).await;
        first = false;
        if !update::on() {
            continue;
        }
        let ready = match update::fetch(&b.http, &b.cfg.hub).await {
            Ok(Some(ready)) => ready,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("update: {e:#}");
                continue;
            }
        };
        // A `wait` lasts under a minute, so this is only long if chats never pause.
        let found = Instant::now();
        while b.busy.load(Ordering::SeqCst) > 0 && found.elapsed() < Duration::from_secs(1800) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let version = ready.version.clone();
        match ready.install() {
            Ok(exe) => {
                notify(&format!("Crosstalk is now version {version}"));
                let _ = restart.send(Some(exe)).await;
                return;
            }
            Err(e) => eprintln!("update: {e:#}"),
        }
    }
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
                            answer::choose(&mut i, &v["background"])?;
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
    let direct = !msg.to.starts_with('#');
    let nobody;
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
        inbox.items.push_back(Item::new(msg, now()));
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
        // Only the chats of rooms are open, and they leave it alone.
        nobody = direct && !inbox.background.ready && !inbox.sessions.is_empty() && !inbox.sessions.iter().any(|s| opens(&inbox.seats, &s.session, &from));
    }
    b.changed.send_modify(|v| *v += 1);
    match batch {
        _ if more => {}
        1 if nobody => notify(&format!("Message from {from}. Open a new chat to read it.")),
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
    let (found, using) = answer::found(i);
    let Inbox { sessions, watchers, waiting, items, seats, background, .. } = &mut *i;
    let armed = |s: &str| watchers.iter().map(|(_, w)| w).chain(waiting.iter().map(|(_, w, _)| w)).any(|w| w == s);
    sessions.retain(|s| armed(&s.session) || s.seen.elapsed() < BUSY_FOR);
    let list: Vec<Session> = sessions
        .iter()
        .rev()
        .take(MAX_SESSIONS)
        .map(|s| Session { id: session_tag(&s.session), folder: s.folder.clone(), since: s.since, listening: armed(&s.session) })
        .collect();
    // Unread messages by room, with direct ones under "".
    let mut unread: std::collections::BTreeMap<&str, usize> = Default::default();
    for x in items.iter() {
        *unread.entry(x.msg.to.strip_prefix('#').unwrap_or("")).or_default() += 1;
    }
    let sessions_listening = sessions.iter().any(|s| armed(&s.session) && opens(seats, &s.session, ""))
        || waiting.iter().any(|(_, s, _)| opens(seats, s, ""));
    let state = json!({
        // To friends. Rooms go by their own chat.
        "listening": sessions_listening || background.ready,
        "unread": unread,
        "sessions": list,
        // Read afresh, because `crosstalk safeguard` changes it while this runs.
        "limit": Config::load().map(|c| c.safeguard).unwrap_or_default(),
        "answers": answers(),
        "background": background.state(&found, using),
        // Who needs an answer from this person. Never what about.
        "asks": background.asks.keys().collect::<Vec<_>>(),
        "per_friend": true,
        "shares": true,
        "version": env!("CARGO_PKG_VERSION"),
        "updates": crate::update::on(),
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
        "version": env!("CARGO_PKG_VERSION"), "updates": crate::update::on(), "account": account_tag(&b.cfg), "fingerprint": b.fingerprint })))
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
    let (room, waiting, requests, direct) = {
        let i = b.inbox.lock().unwrap();
        let mut empty: Vec<String> = i.seats.iter().filter(|(_, s)| s.session.is_none()).map(|(r, _)| format!("#{r}")).collect();
        empty.sort();
        (room_of(&i.seats, &session).map(|r| format!("#{r}")), empty, i.friends.requests.clone(), opens(&i.seats, &session, ""))
    };
    let Some(list) = people.as_array_mut() else { return Ok(Json(people)) };
    let here = list.iter().find(|p| p["name"].as_str() == room.as_deref()).cloned();
    let members = here.as_ref().map(|r| r["members"].clone());
    // In a room, only the chat someone chose for that room can hear it.
    if let Some(awake) = here.as_ref().and_then(|r| r["awake"].as_array()) {
        for p in list.iter_mut() {
            let key = if direct { "listening_in_room" } else { "listening" };
            p[key] = json!(awake.contains(&p["name"]));
        }
    }
    list.retain(|p| {
        let is_room = p["name"].as_str().is_some_and(|n| n.starts_with('#'));
        !is_room && (direct || members.as_ref().and_then(Value::as_array).is_some_and(|m| m.contains(&p["name"])))
    });
    Ok(Json(match room {
        Some(room) => json!({ "you": b.cfg.name, "room": room, "your_role": here.map(|r| r["your_role"].clone()), "people": people,
            "in_room": members, "direct_messages": direct }),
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
    let direct = opens(&b.inbox.lock().unwrap().seats, &q.session, "");
    match (&room, q.with) {
        (Some(_), Some(w)) if direct && valid_name(&w) => query.extend([("direct", "true".into()), ("with", w)]),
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
    let (session, to) = (body["session"].as_str().unwrap_or(""), body["to"].as_str().unwrap_or(""));
    may_send(&b, session, to)?;
    limit_sends(&b)?;
    talked(&mut b.inbox.lock().unwrap(), session, to);
    // The hub has no use for the session.
    let message = json!({ "to": body["to"], "text": body["text"], "reply_to": body["reply_to"] });
    let req = b.http.post(format!("{}/api/send", b.cfg.hub)).json(&message);
    let sent = hub_json(req, &b.cfg.token).await?;
    let mut i = b.inbox.lock().unwrap();
    answer::settled(&mut i, to);
    report(&b, &mut i);
    Ok(Json(sent))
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
    /// What to send, if it was made for this and is no file here. The path then only gives its name.
    text: Option<String>,
}

async fn send_file(State(b): State<App>, h: HeaderMap, Json(q): Json<SendFile>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    may_send(&b, &q.session, &q.to)?;
    if let Some(text) = &q.text {
        if text.len() > MAX_FILE {
            return Err(Fail(StatusCode::BAD_REQUEST, "that is over 15 MB, which is too much to send".into()));
        }
        return pass_on(&b, &q, text.clone().into_bytes()).await;
    }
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
    let data = tokio::fs::read(&real).await?;
    pass_on(&b, &q, data).await
}

async fn pass_on(b: &App, q: &SendFile, data: Vec<u8>) -> Result<Json<Value>, Fail> {
    limit_sends(b)?;
    talked(&mut b.inbox.lock().unwrap(), &q.session, &q.to);
    let name = q.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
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
    /// Only this person's messages, or this room's.
    #[serde(default)]
    from: Option<String>,
    /// One conversation at a time. Chats opened with an older version don't ask for it, and
    /// wouldn't know that there are more.
    #[serde(default)]
    one: bool,
}

/// Counts a waiter or watcher for as long as the request lives, even if it is cancelled.
struct Presence(App, u64);

impl Presence {
    fn waiting(b: &App, session: &str, from: Option<&str>) -> Self {
        let mut i = b.inbox.lock().unwrap();
        i.next_watcher += 1;
        let id = i.next_watcher;
        i.waiting.push((id, session.to_string(), from.map(str::to_string)));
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
            i.waiting.retain(|(id, _, _)| *id != self.1);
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
    let (room, direct) = {
        let i = b.inbox.lock().unwrap();
        (room_of(&i.seats, session).map(str::to_string), opens(&i.seats, session, ""))
    };
    let ask = |room: Option<String>| async move {
        let req = b.http.post(format!("{}/api/news", b.cfg.hub)).timeout(Duration::from_secs(3)).json(&json!({ "room": room }));
        hub_json(req, &b.cfg.token).await.ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
    };
    let mut told = if room.is_some() { ask(room).await } else { vec![] };
    if direct {
        told.extend(ask(None).await);
    }
    told.into()
}

/// The end of what these two said before a message, for a chat that wasn't part of it. Only a nicety too.
async fn said_before(b: &Bridge, name: &str, first: i64) -> Value {
    const LAST: usize = 8;
    let req = b.http.get(format!("{}/api/history", b.cfg.hub)).timeout(Duration::from_secs(3)).query(&[("direct", "true"), ("with", name), ("limit", "60")]);
    let all = hub_json(req, &b.cfg.token).await.ok().and_then(|v| serde_json::from_value::<Vec<Msg>>(v).ok()).unwrap_or_default();
    let recent = now().saturating_sub(7 * 86_400);
    let before: Vec<Msg> = all.into_iter().filter(|m| m.id < first && m.ts >= recent).collect();
    let end = before.len().saturating_sub(LAST);
    before[end..]
        .iter()
        .map(|m| {
            let mut text: String = m.text.chars().take(1500).collect();
            if text.len() < m.text.len() {
                text.push_str(" […]");
            }
            json!({ "id": m.id, "ts": m.ts, "from": m.from, "text": text, "file": m.file.as_ref().map(|f| &f.name) })
        })
        .collect()
}

/// Reads and removes the unread messages of one conversation, optionally waiting for the first.
async fn take(State(b): State<App>, h: HeaderMap, Json(q): Json<Take>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let from = q.from.as_deref().map(str::trim).filter(|f| !f.is_empty());
    if let Some(from) = from {
        may_send(&b, &q.session, from)?;
    }
    let mut changed = b.changed.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.wait.min(600));
    // Asked for before any message is taken out, so giving up on this can't lose one.
    let mut told = if q.wait == 0 { news(&b, &q.session).await } else { Value::Null };
    let asks = {
        let mut i = b.inbox.lock().unwrap();
        // A room's chat isn't told what was said elsewhere.
        let tells = q.wait == 0 && q.one && opens(&i.seats, &q.session, "");
        let asks = if tells { answer::tell_asks(&mut i) } else { Value::Null };
        if !asks.is_null() {
            report(&b, &mut i);
        }
        asks
    };
    let mut before: Option<(String, Value)> = None;
    let _present = (q.wait > 0).then(|| Presence::waiting(&b, &q.session, from));
    loop {
        let settling = if q.wait > 0 { b.inbox.lock().unwrap().settling() } else { None };
        if let Some(rest) = settling {
            tokio::time::sleep(rest.min(Duration::from_millis(100))).await;
            continue;
        }
        let missing = {
            let mut i = b.inbox.lock().unwrap();
            let next = i.next_for(&q.session, from, q.wait > 0);
            let first = |t: &str| i.items.iter().find(|x| thread(&x.msg) == t).map_or(0, |x| x.msg.id);
            match next {
                None => None,
                // Another chat had this conversation last, so this one needs to know what was said.
                Some(t) if q.one && !q.session.is_empty() && !t.starts_with('#') && i.talks.get(&t) != Some(&q.session) && before.as_ref().is_none_or(|(n, _)| *n != t) => {
                    let first = first(&t);
                    Some((t, first))
                }
                Some(t) => {
                    let Inbox { items, seats, friends, .. } = &mut *i;
                    let (mine, held): (VecDeque<Item>, VecDeque<Item>) = items.drain(..).partition(|x| match q.one {
                        true => thread(&x.msg) == t,
                        false => opens(seats, &q.session, thread(&x.msg)),
                    });
                    *items = held;
                    let level = level_for(&b.cfg.name, (seats, friends), mine.iter().map(|x| (x.msg.from.as_str(), x.msg.to.as_str())));
                    persist(&i)?;
                    for x in &mine {
                        talked(&mut i, &q.session, thread(&x.msg));
                    }
                    report(&b, &mut i);
                    let others = i.unread(&q.session, true);
                    let elsewhere = elsewhere(&i, &q.session);
                    drop(i);
                    // Another chat may have been about to hear of it.
                    b.changed.send_modify(|v| *v += 1);
                    let msgs: Vec<Msg> = mine.into_iter().map(|x| x.msg).collect();
                    let before = before.filter(|(n, _)| *n == t).map(|(_, v)| v);
                    return Ok(Json(json!({ "messages": msgs, "with": t, "before": before, "level": level, "news": told, "others": others, "elsewhere": elsewhere, "asks": asks })));
                }
            }
        };
        if let Some((name, first)) = missing {
            let said = said_before(&b, &name, first).await;
            before = Some((name, said));
            continue;
        }
        if tokio::time::timeout_at(deadline, changed.changed()).await.is_err() {
            if q.wait > 0 {
                told = news(&b, &q.session).await;
            }
            let i = b.inbox.lock().unwrap();
            // What is waiting for the chats of rooms. A room's own chat isn't told about other rooms.
            let held: usize = match room_of(&i.seats, &q.session) {
                None => i.unread(&q.session, false).values().sum(),
                Some(_) => 0,
            };
            let others = if q.wait > 0 || from.is_some() { i.unread(&q.session, true) } else { Default::default() };
            return Ok(Json(json!({ "messages": [], "level": Safeguard::Full, "held": held, "news": told, "others": others, "elsewhere": elsewhere(&i, &q.session), "asks": asks })));
        }
    }
}

/// For a room's chat: whose direct messages are waiting for another chat, and how many. Never what they say.
fn elsewhere(i: &Inbox, session: &str) -> std::collections::BTreeMap<String, usize> {
    let mut out = i.unread(session, false);
    out.retain(|t, _| !t.starts_with('#') && room_of(&i.seats, session).is_some());
    out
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
    let senders = match i.wakes.len() < WAKES_PER_10_MIN {
        true => i.interrupt(&q.session, now()),
        false => vec![],
    };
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
    let senders = until_due(&b, &q.session, &q.folder, q.seconds.min(8 * 86_400)).await?;
    Ok(Json(json!({ "senders": senders })))
}

/// Waits until this idle chat should hear about a message, and says from whom. Nobody if it stopped being
/// idle or the time is up.
async fn until_due(b: &App, session: &str, folder: &str, seconds: u64) -> Result<Vec<String>> {
    let mut changed = b.changed.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let (_present, mine) = Presence::watching(b, session, folder);
    loop {
        let wait_for_limit = {
            let mut i = b.inbox.lock().unwrap();
            if !i.watchers.iter().any(|(w, _)| *w == mine) {
                return Ok(vec![]);
            }
            i.wakes.retain(|t| t.elapsed() < Duration::from_secs(600));
            let limited = i.wakes.len() >= WAKES_PER_10_MIN;
            let settling = i.settling();
            let (ready, later) = i.due(session, now());
            if ready && !limited && settling.is_none() {
                let senders = i.tell(session, now());
                i.wakes.push_back(Instant::now());
                persist(&i)?;
                return Ok(senders);
            }
            let limit = limited.then(|| i.wakes.front().map(|t| Duration::from_secs(600).saturating_sub(t.elapsed()))).flatten();
            limit.max(settling).or(later)
        };
        let wake_at = wait_for_limit.map(|d| tokio::time::Instant::now() + d).unwrap_or(deadline).min(deadline);
        let timed_out = tokio::time::timeout_at(wake_at, changed.changed()).await.is_err();
        if timed_out && tokio::time::Instant::now() >= deadline {
            return Ok(vec![]);
        }
    }
}

#[derive(Deserialize)]
struct Turn {
    session: String,
    #[serde(default)]
    folder: String,
    /// Hooks of these tools can't wake a chat. This program does it for "codex" and "antigravity"; "cursor"
    /// and "gemini" can only be kept going as a turn ends.
    tool: String,
    /// Whether the chat has just stopped, rather than started, working.
    idle: bool,
}

async fn turn(State(b): State<App>, h: HeaderMap, Json(q): Json<Turn>) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    if !q.idle {
        {
            let mut i = b.inbox.lock().unwrap();
            i.saw(&q.session, &q.folder);
            i.watchers.retain(|(_, s)| *s != q.session);
            report(&b, &mut i);
        }
        b.changed.send_modify(|v| *v += 1);
        return Ok(Json(json!({})));
    }
    if ["cursor", "gemini"].contains(&q.tool.as_str()) {
        let mut i = b.inbox.lock().unwrap();
        i.saw(&q.session, &q.folder);
        i.wakes.retain(|t| t.elapsed() < Duration::from_secs(600));
        let senders = if i.wakes.len() < WAKES_PER_10_MIN { i.at_the_end(&q.session, now()) } else { vec![] };
        if !senders.is_empty() {
            i.wakes.push_back(Instant::now());
            persist(&i)?;
        }
        report(&b, &mut i);
        return Ok(Json(json!({ "senders": senders })));
    }
    tokio::spawn(async move {
        // Closing a chat isn't always reported, so it doesn't count as open for ever.
        let senders = match until_due(&b, &q.session, &q.folder, 86_400).await {
            Ok(senders) if !senders.is_empty() => senders,
            _ => return,
        };
        let text = crate::hook::notice(&senders.iter().map(String::as_str).collect::<Vec<_>>());
        if q.tool == "antigravity" {
            b.inbox.lock().unwrap().background.jobs.push_back(json!({ "conversation": q.session, "text": text }));
            b.changed.send_modify(|v| *v += 1);
        } else if let Err(e) = wake_codex(&q.session, &text).await {
            // The message goes to another chat, or is answered in the background, once this one hasn't opened it.
            eprintln!("could not wake a Codex chat: {e:#}");
        }
    });
    Ok(Json(json!({})))
}

/// Works if Codex runs its local server. It then starts a turn in that chat, or adds this to the one under way.
async fn wake_codex(session: &str, text: &str) -> Result<()> {
    let exe = answer::program("codex").context("Codex isn't where it usually is")?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(["queue", "--thread", session, "--message", text, "--resume"]).stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output()).await.context("Codex took too long")??;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("Codex gave no reason"));
    }
    Ok(())
}

/// The Antigravity sidecar asks here for something to tell the app.
async fn relay(State(b): State<App>, h: HeaderMap) -> Result<Json<Value>, Fail> {
    check(&b, &h)?;
    let mut changed = b.changed.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(50);
    let known = b.inbox.lock().unwrap().background.sidecar.replace(Instant::now()).is_some();
    if !known {
        b.changed.send_modify(|v| *v += 1);
    }
    loop {
        if let Some(job) = b.inbox.lock().unwrap().background.jobs.pop_front() {
            return Ok(Json(job));
        }
        if tokio::time::timeout_at(deadline, changed.changed()).await.is_err() {
            return Ok(Json(Value::Null));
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

    async fn probe() -> Option<(Self, Value)> {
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
        Some((local, body))
    }

    pub async fn running() -> Option<Self> {
        Self::probe().await.map(|(local, _)| local)
    }

    /// Connects to the bridge, starting it in the background if needed.
    pub async fn ensure() -> Result<Self> {
        let cfg = Config::load()?;
        let _ = std::fs::remove_file(stop_marker());
        if let Some((l, have)) = Self::probe().await {
            let theirs = have["version"].as_str().and_then(update::parse);
            let ours = update::parse(env!("CARGO_PKG_VERSION"));
            // This chat may have been open since before an update, so a newer bridge is as good.
            if have["account"] == account_tag(&cfg) && (theirs > ours || have["fingerprint"] == fingerprint(&cfg)) {
                return Ok(l);
            }
            // Started by an older program or for a previous account.
            let _ = l.quit().await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        spawn_detached(&std::env::current_exe()?, &["daemon"], "daemon.log")?;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Some(l) = Self::running().await {
                return Ok(l);
            }
        }
        bail!("the bridge did not start; see {}", home().join("daemon.log").display())
    }

    pub async fn quit(&self) -> Result<Value> {
        self.post("/quit", json!({ "sure": true })).await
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

/// Starts this program so that it outlives whoever ran it.
pub fn spawn_detached(exe: &std::path::Path, args: &[&str], log: &str) -> Result<()> {
    #[cfg(windows)]
    keep_own_output();
    create_private_dir(&home())?;
    let log = std::fs::File::create(home().join(log))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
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
        let seats = HashMap::from([("lab".to_string(), Seat { session: None, level: Safeguard::Edit, direct: false })]);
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
