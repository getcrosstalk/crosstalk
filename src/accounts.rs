// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Web accounts: "Sign in with Google" tied to a hub name.
//!
//! The browser gets an ID token from Google and posts it here, so only the
//! public client ID is needed; there is no client secret to keep. Someone new
//! opens a friend's link and chooses a name. The person running the server can
//! also give a name to an email or a single-use invite. github.rs is the other way in.
//! A server with neither signs people in with a one-time link from their own connected computer.

use super::*;
use super::standing::{Can, Role, State as Standing};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};

const SESSION_SECONDS: u64 = 30 * 86_400;
const COOKIE: &str = "ct_session";

pub const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS accounts(sub TEXT PRIMARY KEY, email TEXT NOT NULL, name TEXT NOT NULL UNIQUE,
        owner INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS links(email TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, owner INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS claims(code TEXT PRIMARY KEY, name TEXT NOT NULL, expires INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS sessions(hash TEXT PRIMARY KEY, sub TEXT NOT NULL, expires INTEGER NOT NULL);";

#[derive(Default)]
pub struct Google {
    client_id: String,
    pub(super) public_url: String,
    keys: tokio::sync::Mutex<Option<(Instant, JwkSet)>>,
}

impl Google {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).unwrap_or_default().trim().to_string();
        Google {
            client_id: var("CROSSTALK_GOOGLE_CLIENT_ID"),
            public_url: var("CROSSTALK_PUBLIC_URL").trim_end_matches('/').to_string(),
            keys: Default::default(),
        }
    }

    /// Whether people sign in with Google here.
    pub(super) fn on(&self) -> bool {
        !self.client_id.is_empty()
    }
}

/// Starts the account number of someone who signed in with a link from their computer.
const LOCAL: &str = "local:";

#[derive(Deserialize)]
struct Claims {
    sub: String,
    email: String,
    email_verified: bool,
    /// Only used to suggest names. It isn't stored unless the person keeps it as theirs.
    #[serde(default)]
    given_name: String,
}

fn verify(token: &str, client_id: &str, keys: &JwkSet) -> Option<Claims> {
    let kid = decode_header(token).ok()?.kid?;
    let key = DecodingKey::from_jwk(keys.find(&kid)?).ok()?;
    let mut rules = Validation::new(Algorithm::RS256);
    rules.set_audience(&[client_id]);
    rules.set_issuer(&["accounts.google.com", "https://accounts.google.com"]);
    rules.set_required_spec_claims(&["exp", "aud", "iss", "sub"]);
    decode::<Claims>(token, &key, &rules).ok().map(|d| d.claims).filter(|c| c.email_verified)
}

/// Google rotates its keys, so refetch when an unknown one turns up, at most once a minute.
async fn keys_for(google: &Google, token: &str) -> Result<JwkSet, Fail> {
    let kid = decode_header(token).ok().and_then(|h| h.kid).ok_or_else(refused)?;
    let mut cache = google.keys.lock().await;
    let stale = match &*cache {
        Some((at, set)) => at.elapsed() > Duration::from_secs(3600) || (set.find(&kid).is_none() && at.elapsed() > Duration::from_secs(60)),
        None => true,
    };
    if stale {
        let set: JwkSet = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?
            .get("https://www.googleapis.com/oauth2/v3/certs")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        *cache = Some((Instant::now(), set));
    }
    Ok(cache.as_ref().expect("filled above").1.clone())
}

fn refused() -> Fail {
    fail(StatusCode::UNAUTHORIZED, "Google sign-in was not accepted")
}

/// Records that `email` may sign in as `name`.
pub fn link(db: &Connection, name: &str, email: &str, owner: bool) -> Result<()> {
    let email = email.trim().to_ascii_lowercase();
    if !valid_name(name) || !email.contains('@') {
        bail!("give a valid name and email address");
    }
    db.execute("DELETE FROM links WHERE email=?1 OR name=?2", params![email, name])?;
    db.execute("INSERT INTO links(email,name,owner) VALUES(?1,?2,?3)", params![email, name, owner])?;
    Ok(())
}

pub fn forget(db: &Connection, name: &str) -> Result<usize> {
    db.execute("DELETE FROM sessions WHERE sub IN (SELECT sub FROM accounts WHERE name=?1)", [name])?;
    db.execute("DELETE FROM claims WHERE name=?1", [name])?;
    db.execute("DELETE FROM logins WHERE sub IN (SELECT sub FROM accounts WHERE name=?1)", [name])?;
    Ok(db.execute("DELETE FROM accounts WHERE name=?1", [name])? + db.execute("DELETE FROM links WHERE name=?1", [name])?)
}

/// The name this Google or GitHub account holds, creating the account if a link or invite allows it.
fn admit(db: &Connection, sub: &str, email: &str, invite: Option<&str>) -> Result<Option<String>> {
    let email = email.to_ascii_lowercase();
    let existing: Option<String> = db.query_row("SELECT name FROM accounts WHERE sub=?1", [sub], |r| r.get(0)).optional()?;
    if existing.is_some() {
        return Ok(existing);
    }
    let mut found: Option<(String, bool)> = db
        .query_row("SELECT name,owner FROM links WHERE email=?1 AND email<>''", [&email], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if found.is_none() {
        if let Some(code) = invite {
            found = db
                .query_row("SELECT name FROM invites WHERE code=?1 AND expires>=?2", params![sha256_hex(code), now()], |r| {
                    Ok((r.get(0)?, false))
                })
                .optional()?;
        }
    }
    if found.is_none() {
        if let Some(code) = invite {
            // A link from the person's own computer. It works once.
            found = db
                .query_row("DELETE FROM claims WHERE code=?1 AND expires>=?2 RETURNING name", params![sha256_hex(code), now()], |r| {
                    Ok((r.get(0)?, false))
                })
                .optional()?;
        }
    }
    let Some((name, owner)) = found else { return Ok(None) };
    // The owner has asked them back.
    db.execute("DELETE FROM barred WHERE sub=?1", [sub])?;
    // They signed in with links before this server had another way.
    db.execute("DELETE FROM sessions WHERE sub=?1", [format!("{LOCAL}{name}")])?;
    db.execute("DELETE FROM accounts WHERE sub=?1", [format!("{LOCAL}{name}")])?;
    // A name has one account behind it. Someone else holding it blocks this one.
    let added = db.execute(
        "INSERT OR IGNORE INTO accounts(sub,email,name,owner,created) VALUES(?1,?2,?3,?4,?5)",
        params![sub, email, name, owner, now()],
    )?;
    if added == 1 && owner {
        standing::set_role(db, &name, standing::OWNER)?;
    }
    Ok((added == 1).then_some(name))
}

/// An account for someone new. The caller has checked that the name is free.
pub fn create(db: &Connection, sub: &str, email: &str, name: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO accounts(sub,email,name,owner,created) VALUES(?1,?2,?3,0,?4)",
        params![sub, email.to_ascii_lowercase(), name, now()],
    )?;
    Ok(())
}

pub struct Me {
    pub name: String,
    pub role: Role,
    email: String,
    sub: String,
    since: i64,
    standing: Standing,
}

/// The signed-in person, unless they are waiting for approval or suspended.
pub fn signed_in(hub: &Hub, headers: &HeaderMap) -> Result<Me, Fail> {
    let me = anyone_signed_in(hub, headers)?;
    standing::good(me.standing)?;
    Ok(me)
}

/// Also people who can't use the server, for what they may still do: read why, sign out,
/// take their data and leave.
fn anyone_signed_in(hub: &Hub, headers: &HeaderMap) -> Result<Me, Fail> {
    let token = session_cookie(headers).ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "not signed in"))?;
    let db = hub.db.lock().unwrap();
    let (name, email, sub, since): (String, String, String, i64) = db
        .query_row(
            "SELECT a.name,a.email,a.sub,a.created FROM sessions s JOIN accounts a ON a.sub=s.sub WHERE s.hash=?1 AND s.expires>=?2",
            params![sha256_hex(token), now()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "not signed in"))?;
    let (role, standing) = standing::of(&db, &name)?;
    Ok(Me { name, role, email, sub, since, standing })
}

fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    cookie_named(headers, COOKIE)
}

pub fn cookie_named<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

fn cookie(value: &str, age: u64) -> (header::HeaderName, String) {
    (header::SET_COOKIE, format!("{COOKIE}={value}; Path=/; Max-Age={age}; HttpOnly; Secure; SameSite=Lax"))
}

const CLAIM_SECONDS: u64 = 30 * 60;

/// `crosstalk account`: a joined computer asks for a link to make its account.
pub(super) async fn claim_link(State(hub): State<App>, headers: HeaderMap) -> Result<Json<Value>, Fail> {
    let name = user_for(&hub, &headers)?;
    if hub.google.public_url.is_empty() {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "the hub does not know its public address"));
    }
    let db = hub.db.lock().unwrap();
    let google = hub.has_sign_in();
    let has: bool =
        db.query_row("SELECT EXISTS(SELECT 1 FROM accounts WHERE name=?1 AND sub NOT LIKE 'local:%')", [&name], |r| r.get(0))?;
    // Without Google or GitHub, a link like this is the only way in, so there is always another.
    if has && google {
        return Ok(Json(json!({ "account": true, "google": true, "link": format!("{}/account", hub.google.public_url) })));
    }
    let code = random_hex(16);
    db.execute("DELETE FROM claims WHERE name=?1 OR expires<?2", params![name, now()])?;
    db.execute("INSERT INTO claims(code,name,expires) VALUES(?1,?2,?3)", params![sha256_hex(&code), name, now() + CLAIM_SECONDS])?;
    Ok(Json(json!({ "account": false, "google": google, "link": format!("{}/account#{code}", hub.google.public_url) })))
}

// Every POST takes a JSON body: another site cannot send one without CORS permission.

#[derive(Deserialize)]
struct SignIn {
    credential: String,
    invite: Option<String>,
    /// The username someone new wants.
    name: Option<String>,
    /// And the name people see.
    display: Option<String>,
}

async fn sign_in(State(hub): State<App>, Json(q): Json<SignIn>) -> Result<Response, Fail> {
    if hub.google.client_id.is_empty() {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "Google sign-in is not set up yet"));
    }
    let keys = keys_for(&hub.google, &q.credential).await?;
    let claims = verify(&q.credential, &hub.google.client_id, &keys).ok_or_else(refused)?;
    let who = people::Newcomer { sub: &claims.sub, email: &claims.email, first_name: &claims.given_name };
    Ok(enter(&hub, &who, q.invite.as_deref(), q.name.as_deref(), q.display.as_deref())?.into_response())
}

/// How signing in went for someone Google or GitHub has vouched for.
pub enum Entered {
    /// With the new session's key.
    In(String),
    NeedsName { name: String, display: String },
}

impl IntoResponse for Entered {
    fn into_response(self) -> Response {
        match self {
            Entered::In(token) => ([cookie(&token, SESSION_SECONDS)], Json(json!({}))).into_response(),
            Entered::NeedsName { name, display } => Json(json!({ "choose_name": name, "display": display })).into_response(),
        }
    }
}

pub fn enter(hub: &Hub, who: &people::Newcomer, invite: Option<&str>, name: Option<&str>, display: Option<&str>) -> Result<Entered, Fail> {
    let mut db = hub.db.lock().unwrap();
    let db = db.transaction()?;
    if admit(&db, who.sub, who.email, invite)?.is_none() {
        match people::sign_up(&db, who, invite.unwrap_or(""), name)? {
            people::SignUp::Done => {
                if let (Some(name), Some(display)) = (name, display) {
                    profiles::set(&db, name, profiles::Profile { display: display.into(), ..Default::default() })?;
                }
            }
            people::SignUp::NeedsName(name) => return Ok(Entered::NeedsName { name, display: who.first_name.into() }),
            people::SignUp::NoLink => {
                return Err(fail(StatusCode::FORBIDDEN, "This account isn't on Crosstalk yet. This server needs an invite link from someone who uses it."))
            }
        }
    }
    let token = start_session(&db, who.sub)?;
    db.commit()?;
    Ok(Entered::In(token))
}

/// The new session's key, for its cookie.
fn start_session(db: &Connection, sub: &str) -> rusqlite::Result<String> {
    let token = random_hex(32);
    db.execute("DELETE FROM sessions WHERE expires < ?1", [now()])?;
    db.execute(
        "INSERT INTO sessions(hash,sub,expires) VALUES(?1,?2,?3)",
        params![sha256_hex(&token), sub, now() + SESSION_SECONDS],
    )?;
    Ok(token)
}

#[derive(Deserialize)]
struct Code {
    code: String,
}

/// On a server without Google or GitHub: signs in with the link `crosstalk account` prints. It works once.
async fn sign_in_by_link(State(hub): State<App>, Json(q): Json<Code>) -> Result<Response, Fail> {
    if hub.has_sign_in() {
        return Err(fail(StatusCode::FORBIDDEN, "this server signs people in with Google or GitHub"));
    }
    let token = {
        let mut db = hub.db.lock().unwrap();
        let db = db.transaction()?;
        let name: String = db
            .query_row("DELETE FROM claims WHERE code=?1 AND expires>=?2 RETURNING name", params![sha256_hex(&q.code), now()], |r| r.get(0))
            .optional()?
            .ok_or_else(|| fail(StatusCode::FORBIDDEN, "this sign-in link is used or expired; run `crosstalk account` for a new one"))?;
        let sub: Option<String> = db.query_row("SELECT sub FROM accounts WHERE name=?1", [&name], |r| r.get(0)).optional()?;
        let sub = match sub {
            Some(sub) => sub,
            None => {
                let sub = format!("{LOCAL}{name}");
                create(&db, &sub, "", &name)?;
                sub
            }
        };
        let token = start_session(&db, &sub)?;
        db.commit()?;
        token
    };
    Ok(([cookie(&token, SESSION_SECONDS)], Json(json!({}))).into_response())
}

async fn sign_out(State(hub): State<App>, headers: HeaderMap, Json(_): Json<Value>) -> Result<Response, Fail> {
    if let Some(token) = session_cookie(&headers) {
        hub.db.lock().unwrap().execute("DELETE FROM sessions WHERE hash=?1", [sha256_hex(token)])?;
    }
    Ok(([cookie("", 0)], Json(json!({}))).into_response())
}

async fn page() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("account.html"))
}

async fn config(State(hub): State<App>) -> Result<Json<Value>, Fail> {
    let open = standing::rules(&hub.db.lock().unwrap())?.joining == standing::Joining::Anyone;
    Ok(Json(json!({ "google_client_id": hub.google.client_id, "github": hub.github.on(), "open": open, "connect": true })))
}

async fn me(State(hub): State<App>, headers: HeaderMap) -> Result<Json<Value>, Fail> {
    let me = anyone_signed_in(&hub, &headers)?;
    // What they sign in as.
    let email = match me.email.as_str() {
        "" => hub.db.lock().unwrap().query_row("SELECT login||' on GitHub' FROM logins WHERE sub=?1", [&me.sub], |r| r.get(0)).optional()?,
        email => Some(email.to_string()),
    };
    if me.standing != Standing::Ok {
        return Ok(Json(json!({ "name": me.name, "email": email, "state": me.standing })));
    }
    let db = hub.db.lock().unwrap();
    let rules = standing::rules(&db)?;
    let joined: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM users WHERE name=?1)", [&me.name], |r| r.get(0))?;
    let names = people::visible(&db, &me.name)?;
    let blocked = people::blocked_by(&db, &me.name)?;
    let (joined_rooms, used) = (rooms::of(&db, &me.name)?, rooms::used(&db, &me.name)?);
    // A server that doesn't know its own address, or has no way to sign up, works without links.
    let link = match hub.has_sign_in() && standing::can_bring(&db, &me.role)? {
        true => people::referral_link(&hub, &db, &me.name, "", false).ok(),
        false => None,
    };
    let brought = people::brought(&db, &me.name)?;
    let chosen = people::preferences(&db, &me.name)?;
    let levels = friends::levels(&db, &me.name)?;
    let (asked, asking) = (friends::asked(&db, &me.name)?, friends::asking(&db, &me.name)?);
    let github = github::panel(&hub.github, &db, &me.name)?;
    let no_computer = people::without_computer(&db, &me.name)?;
    let (activity, busy) = activity(&db, &me.name)?;
    // What the menu counts for whoever deals with it, where that happens on the website.
    let runs = me.role.runs() && !hub.hosted;
    let todo: Option<i64> = runs
        .then(|| {
            db.query_row(
                "SELECT (SELECT COUNT(*) FROM reports WHERE ?1) + (SELECT COUNT(*) FROM standing WHERE state='waiting' AND ?2)",
                [me.role.may(Can::Reports), me.role.may(Can::Add)],
                |r| r.get(0),
            )
        })
        .transpose()?;
    // Whole profiles for people they can reach. Of anyone else on the page, only what they go by.
    let mut profiles = serde_json::Map::new();
    let met = asked.iter().chain(&brought).chain(github["people"].as_array().into_iter().flatten()).filter_map(|p| p["name"].as_str());
    for name in met.chain(joined_rooms.iter().flat_map(|r| r.members.iter().map(|m| m.name.as_str()))) {
        profiles.insert(name.into(), json!(profiles::brief(&db, name)?));
    }
    for name in names.iter().chain(&no_computer).chain([&me.name]) {
        profiles.insert(name.clone(), json!(profiles::of(&db, name)?));
    }
    let due = waiting::count(&db, &me.name)?;
    drop(db);
    let conns = hub.conns.lock().unwrap();
    let person = |name: &str| {
        let c = conns.get(name);
        json!({ "name": name, "online": c.is_some(), "listening": c.is_some_and(|c| c.listening) })
    };
    let mine = conns.get(&me.name);
    let mut computer = person(&me.name);
    // Folder names are shown to their owner only.
    computer["sessions"] = json!(mine.map(|c| {
        // `room` is the one a chat has been used for: "" once that room has closed, null if none.
        let with_room = |s: &Session| json!({ "id": s.id, "folder": s.folder, "since": s.since, "listening": s.listening, "room": used.get(&s.id) });
        c.sessions.iter().map(with_room).collect::<Vec<_>>()
    }));
    computer["unread"] = json!(mine.map(|c| &c.unread));
    computer["waiting"] = json!(due);
    computer["limit"] = json!(mine.and_then(|c| c.limit));
    computer["answers"] = json!(mine.and_then(|c| c.answers));
    computer["per_friend"] = json!(mine.map(|c| c.per_friend));
    computer["shares"] = json!(mine.map(|c| c.shares));
    computer["background"] = json!(mine.and_then(|c| c.background.as_ref()));
    // Only names of people they can talk to, as a computer could report anything.
    computer["asks"] = json!(mine.map(|c| c.asks.iter().filter(|n| names.contains(*n)).collect::<Vec<_>>()));
    computer["version"] = json!(mine.and_then(|c| c.version.as_ref()));
    computer["updates"] = json!(mine.and_then(|c| c.updates));
    // Without a level, they only share a room.
    let mut people: Vec<Value> = names
        .iter()
        .map(|n| {
            let mut p = person(n);
            p["friend"] = json!(levels.contains_key(n));
            p["level"] = json!(levels.get(n));
            p
        })
        .collect();
    people.extend(no_computer.iter().map(|n| json!({ "name": n, "friend": true, "no_computer": true })));
    let rooms: Vec<Value> = joined_rooms
        .iter()
        .map(|r| {
            let seat = r.members.iter().find(|m| m.name == me.name);
            let members: Vec<Value> = r
                .members
                .iter()
                .map(|m| {
                    let mut p = person(&m.name);
                    // Their other chats don't see this room, so only the chosen one counts.
                    p["listening"] = json!(conns.get(&m.name).is_some_and(|c| awake(c, &m.session)));
                    p["chat"] = json!(!m.session.is_empty());
                    p["part"] = json!(m.part);
                    // What applies is the lower of the room's level and their computer's limit.
                    p["level"] = json!(conns.get(&m.name).and_then(|c| c.limit).map(|l| l.min(m.level)));
                    p
                })
                .collect();
            json!({ "name": r.name, "owner": r.owner, "members": members, "part": seat.map(|m| m.part), "adding": r.adding, "files": r.files,
                "session": seat.map(|m| &m.session), "folder": seat.map(|m| &m.folder), "level": seat.map(|m| m.level), "direct": seat.map(|m| m.direct) })
        })
        .collect();
    Ok(Json(json!({ "name": me.name, "email": email, "since": me.since, "state": me.standing, "joined": joined,
        // On a hosted server nobody has a part in running it here, so there is no role to show.
        "role": if hub.hosted { standing::MEMBER } else { &me.role.name }, "runs": runs, "can": me.role.everyday(), "profiles": profiles,
        "computer": computer, "people": people, "rooms": rooms, "blocked": blocked, "link": link, "brought": brought,
        "answers": chosen.answers, "takes_requests": chosen.requests, "vet": chosen.vet, "background": chosen.background, "answerer": chosen.answerer, "per_hour": chosen.per_hour, "requests": asked, "sent": asking,
        "everyone": rules.everyone, "has_sign_in": hub.has_sign_in(), "github": github, "todo": todo,
        "activity": activity, "busy": busy })))
}

/// Forgets the computer's key. Rooms and friends stay for the next one.
async fn disconnect(State(hub): State<App>, headers: HeaderMap, Json(_): Json<Value>) -> Result<Json<Value>, Fail> {
    let me = signed_in(&hub, &headers)?;
    if !hub.has_sign_in() {
        return Err(fail(StatusCode::BAD_REQUEST, "without Google or GitHub sign-in your computer is how you sign in; ask an admin for a new invite to move to another"));
    }
    hub.db.lock().unwrap().execute("DELETE FROM users WHERE name=?1", [&me.name])?;
    // Dropping the sender closes the connection straight away.
    hub.conns.lock().unwrap().remove(&me.name);
    Ok(Json(json!({})))
}

/// Every browser, this one included.
async fn sign_out_everywhere(State(hub): State<App>, headers: HeaderMap, Json(_): Json<Value>) -> Result<Response, Fail> {
    let me = anyone_signed_in(&hub, &headers)?;
    hub.db.lock().unwrap().execute("DELETE FROM sessions WHERE sub=?1", [&me.sub])?;
    Ok(([cookie("", 0)], Json(json!({}))).into_response())
}

/// Everything stored about this person, as a file. Other people's words only where they were sent to them.
async fn export(State(hub): State<App>, headers: HeaderMap) -> Result<Response, Fail> {
    let me = anyone_signed_in(&hub, &headers)?;
    check_rate(&hub, &format!("{} changes", me.name))?;
    let db = hub.db.lock().unwrap();
    let messages: Vec<Value> = db
        .prepare(
            "SELECT id,ts,sender,recipient,text,file_name FROM messages WHERE sender=?1 OR recipient=?1
                 OR (recipient='all' AND instr(','||delivered||',', ','||?1||',')) ORDER BY id",
        )?
        .query_map([&me.name], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "time": r.get::<_, i64>(1)?, "from": r.get::<_, String>(2)?,
                "to": r.get::<_, String>(3)?, "text": r.get::<_, String>(4)?, "file": r.get::<_, Option<String>>(5)? }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let rooms: Vec<Value> = rooms::of(&db, &me.name)?
        .into_iter()
        .filter_map(|r| {
            let seat = r.members.into_iter().find(|m| m.name == me.name)?;
            Some(json!({ "room": r.name, "owner": r.owner, "role": seat.part, "folder": seat.folder, "level": seat.level }))
        })
        .collect();
    let chosen = people::preferences(&db, &me.name)?;
    let all = json!({
        "name": me.name, "email": me.email, "joined": me.since, "github_account": db.query_row("SELECT login FROM logins WHERE sub=?1", [&me.sub], |r| r.get::<_, String>(0)).optional()?,
        "github_repositories_kept": github::count(&db, &me.name)?, "role": me.role.name, "state": me.standing, "profile": profiles::of(&db, &me.name)?,
        "settings": { "answers": chosen.answers, "friend_requests": chosen.requests, "approve_link_users": chosen.vet,
            "answer_in_background": chosen.background, "background_ai": chosen.answerer, "background_answers_per_hour": chosen.per_hour },
        "friends": people::friends(&db, &me.name)?, "friend_levels": friends::levels(&db, &me.name)?,
        "requests_received": friends::asked(&db, &me.name)?, "requests_sent": friends::asking(&db, &me.name)?,
        "blocked": people::blocked_by(&db, &me.name)?, "joined_through_you": people::brought(&db, &me.name)?,
        "rooms": rooms, "messages": messages,
    });
    Ok((
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"crosstalk-{}.json\"", me.name)),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        serde_json::to_string_pretty(&all)?,
    )
        .into_response())
}

#[derive(Deserialize)]
struct Leaving {
    /// Their own name, typed out, so this can't happen by a slip.
    name: String,
}

/// Deletes the account and everything this person sent or was sent directly.
async fn delete(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Leaving>) -> Result<Response, Fail> {
    let me = anyone_signed_in(&hub, &headers)?;
    if q.name != me.name {
        return Err(fail(StatusCode::BAD_REQUEST, "type your own name to confirm"));
    }
    let files: Vec<String>;
    {
        let mut db = hub.db.lock().unwrap();
        let tx = db.transaction()?;
        if standing::is_last_owner(&tx, &me.name)? {
            return Err(fail(StatusCode::BAD_REQUEST, "make someone else an owner first; the server needs one"));
        }
        // Leaving is not a way round a suspension.
        if me.standing == Standing::Suspended {
            people::bar(&tx, &me.name)?;
        }
        let around = people::visible(&tx, &me.name)?;
        files = tx
            .prepare("SELECT id FROM files WHERE sender=?1 OR recipient=?1")?
            .query_map([&me.name], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        tx.execute("DELETE FROM files WHERE sender=?1 OR recipient=?1", [&me.name])?;
        tx.execute("DELETE FROM messages WHERE sender=?1 OR recipient=?1", [&me.name])?;
        standing::remove_everywhere(&tx, &me.name)?;
        // The name is all that stays, so nobody can pass for them later.
        tx.execute("INSERT OR IGNORE INTO gone VALUES(?1)", [&me.name])?;
        tx.commit()?;
        rooms::push(&hub, &db, &around)?;
    }
    hub.conns.lock().unwrap().remove(&me.name);
    for id in files {
        // Ids come from this server's own database, and are never names someone chose.
        let _ = tokio::fs::remove_file(hub.files.join(id)).await;
    }
    Ok(([cookie("", 0)], Json(json!({}))).into_response())
}

/// A link to connect the signed-in person's own computer. Joining with it
/// replaces the token of any computer connected before.
/// `proof` comes from a computer waiting for this browser, and ties the invite to it. See `signin.rs`.
#[derive(Deserialize)]
struct Connect {
    #[serde(default)]
    proof: String,
}

async fn connect(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Connect>) -> Result<Json<Value>, Fail> {
    let me = signed_in(&hub, &headers)?;
    if !q.proof.is_empty() && (q.proof.len() != 64 || !q.proof.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(fail(StatusCode::BAD_REQUEST, "that setup link is damaged"));
    }
    Ok(Json(json!({ "link": people::own_link(&hub, &me.name, &q.proof)? })))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/account", get(page))
        // A friend's link opens the same page, ready to sign up.
        .route("/join", get(page))
        .route("/api/config", get(config))
        .route("/api/auth/google", post(sign_in))
        .route("/api/auth/link", post(sign_in_by_link))
        .route("/api/auth/logout", post(sign_out))
        .route("/api/me", get(me))
        .route("/api/me/connect", post(connect))
        .route("/api/me/disconnect", post(disconnect))
        .route("/api/me/sign-out-everywhere", post(sign_out_everywhere))
        .route("/api/me/export", get(export))
        .route("/api/me/delete", post(delete))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_gets_in() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch("CREATE TABLE invites(code TEXT PRIMARY KEY, name TEXT NOT NULL, expires INTEGER NOT NULL);
            CREATE TABLE barred(sub TEXT PRIMARY KEY)").unwrap();
        db.execute_batch(github::SCHEMA).unwrap();
        standing::upgrade(&db).unwrap();
        let go = |sub: &str, email: &str, code: Option<&str>| admit(&db, sub, email, code).unwrap();
        assert_eq!(go("1", "a@x.com", None), None);
        assert_eq!(go("1", "a@x.com", Some("wrong")), None);
        link(&db, "ann", "A@x.com", true).unwrap();
        // Ann signed in with links before there was Google. Her Google account takes over.
        create(&db, "local:ann", "", "ann").unwrap();
        assert_eq!(go("1", "a@X.com", None).as_deref(), Some("ann"));
        assert!(standing::of(&db, "ann").unwrap().0.is_owner());
        db.execute("INSERT INTO invites VALUES(?1,'bob',?2)", params![sha256_hex("c"), now() + 60]).unwrap();
        assert_eq!(go("2", "b@x.com", Some("c")).as_deref(), Some("bob"));
        // The same invite cannot give a second Google account bob's name.
        assert_eq!(go("3", "c@x.com", Some("c")), None);
        db.execute("INSERT INTO claims VALUES(?1,'cat',?2)", params![sha256_hex("k"), now() + 60]).unwrap();
        assert_eq!(go("4", "d@x.com", Some("k")).as_deref(), Some("cat"));
        assert_eq!(go("5", "e@x.com", Some("k")), None);
        forget(&db, "bob").unwrap();
        assert_eq!(go("2", "b@x.com", None), None);
    }

    #[test]
    fn rejects_tokens_google_did_not_sign() {
        let keys: JwkSet = serde_json::from_str(r#"{"keys":[]}"#).unwrap();
        assert!(verify("not-a-token", "id", &keys).is_none());
        // {"alg":"none","kid":"k"}.{}.
        assert!(verify("eyJhbGciOiJub25lIiwia2lkIjoiayJ9.e30.", "id", &keys).is_none());
    }
}
