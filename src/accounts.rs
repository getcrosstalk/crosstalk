//! Web accounts: "Sign in with Google" tied to a hub name.
//!
//! The browser gets an ID token from Google and posts it here, so only the
//! public client ID is needed; there is no client secret to keep. A Google
//! account gets a name in one of two ways: the owner links its email to the
//! name, or it presents a live invite.

use super::*;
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
    public_url: String,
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
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    email: String,
    email_verified: bool,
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
    Ok(db.execute("DELETE FROM accounts WHERE name=?1", [name])? + db.execute("DELETE FROM links WHERE name=?1", [name])?)
}

/// The name this Google account holds, creating the account if a link or invite allows it.
fn admit(db: &Connection, sub: &str, email: &str, invite: Option<&str>) -> Result<Option<String>> {
    let email = email.to_ascii_lowercase();
    let existing: Option<String> = db.query_row("SELECT name FROM accounts WHERE sub=?1", [sub], |r| r.get(0)).optional()?;
    if existing.is_some() {
        return Ok(existing);
    }
    let mut found: Option<(String, bool)> = db
        .query_row("SELECT name,owner FROM links WHERE email=?1", [&email], |r| Ok((r.get(0)?, r.get(1)?)))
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
    // A name has one Google account. Someone else holding it blocks this one.
    let added = db.execute(
        "INSERT OR IGNORE INTO accounts(sub,email,name,owner,created) VALUES(?1,?2,?3,?4,?5)",
        params![sub, email, name, owner, now()],
    )?;
    Ok((added == 1).then_some(name))
}

pub(super) struct Me {
    pub(super) name: String,
    email: String,
    owner: bool,
}

pub(super) fn signed_in(hub: &Hub, headers: &HeaderMap) -> Result<Me, Fail> {
    let token = session_cookie(headers).ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "not signed in"))?;
    hub.db
        .lock()
        .unwrap()
        .query_row(
            "SELECT a.name,a.email,a.owner FROM sessions s JOIN accounts a ON a.sub=s.sub WHERE s.hash=?1 AND s.expires>=?2",
            params![sha256_hex(token), now()],
            |r| Ok(Me { name: r.get(0)?, email: r.get(1)?, owner: r.get(2)? }),
        )
        .optional()?
        .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "not signed in"))
}

fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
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
    let has: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM accounts WHERE name=?1)", [&name], |r| r.get(0))?;
    if has {
        return Ok(Json(json!({ "account": true, "link": format!("{}/account", hub.google.public_url) })));
    }
    let code = random_hex(16);
    db.execute("DELETE FROM claims WHERE name=?1 OR expires<?2", params![name, now()])?;
    db.execute("INSERT INTO claims(code,name,expires) VALUES(?1,?2,?3)", params![sha256_hex(&code), name, now() + CLAIM_SECONDS])?;
    Ok(Json(json!({ "account": false, "link": format!("{}/account#{code}", hub.google.public_url) })))
}

// Every POST takes a JSON body: another site cannot send one without CORS permission.

#[derive(Deserialize)]
struct SignIn {
    credential: String,
    invite: Option<String>,
}

async fn sign_in(State(hub): State<App>, Json(q): Json<SignIn>) -> Result<Response, Fail> {
    if hub.google.client_id.is_empty() {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "Google sign-in is not set up yet"));
    }
    let keys = keys_for(&hub.google, &q.credential).await?;
    let claims = verify(&q.credential, &hub.google.client_id, &keys).ok_or_else(refused)?;
    let token = random_hex(32);
    {
        let db = hub.db.lock().unwrap();
        admit(&db, &claims.sub, &claims.email, q.invite.as_deref())?.ok_or_else(|| {
            fail(StatusCode::FORBIDDEN, "this Google account has no place here yet; open your invite link, or ask the owner to add your email")
        })?;
        db.execute("DELETE FROM sessions WHERE expires < ?1", [now()])?;
        db.execute(
            "INSERT INTO sessions(hash,sub,expires) VALUES(?1,?2,?3)",
            params![sha256_hex(&token), claims.sub, now() + SESSION_SECONDS],
        )?;
    }
    Ok(([cookie(&token, SESSION_SECONDS)], Json(json!({}))).into_response())
}

async fn sign_out(State(hub): State<App>, headers: HeaderMap, Json(_): Json<Value>) -> Result<Response, Fail> {
    if let Some(token) = session_cookie(&headers) {
        hub.db.lock().unwrap().execute("DELETE FROM sessions WHERE hash=?1", [sha256_hex(token)])?;
    }
    Ok(([cookie("", 0)], Json(json!({}))).into_response())
}

async fn config(State(hub): State<App>) -> Json<Value> {
    Json(json!({ "google_client_id": hub.google.client_id }))
}

async fn me(State(hub): State<App>, headers: HeaderMap) -> Result<Json<Value>, Fail> {
    let me = signed_in(&hub, &headers)?;
    let names = all_users(&hub)?;
    let joined = names.contains(&me.name);
    let (joined_rooms, used) = {
        let db = hub.db.lock().unwrap();
        (rooms::of(&db, &me.name)?, rooms::used(&db, &me.name)?)
    };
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
    computer["limit"] = json!(mine.and_then(|c| c.limit));
    let people: Vec<Value> = names.iter().filter(|n| **n != me.name).map(|n| person(n)).collect();
    let rooms: Vec<Value> = joined_rooms
        .iter()
        .map(|r| {
            let seat = r.members.iter().find(|m| m.name == me.name);
            let members: Vec<Value> = r
                .members
                .iter()
                .map(|m| {
                    let mut p = person(&m.name);
                    // What applies is the lower of the room's level and their computer's limit.
                    p["level"] = json!(conns.get(&m.name).and_then(|c| c.limit).map(|l| l.min(m.level)));
                    p
                })
                .collect();
            json!({ "name": r.name, "owner": r.owner, "members": members,
                "session": seat.map(|m| &m.session), "folder": seat.map(|m| &m.folder), "level": seat.map(|m| m.level) })
        })
        .collect();
    Ok(Json(json!({ "name": me.name, "email": me.email, "owner": me.owner, "joined": joined,
        "computer": computer, "people": people, "rooms": rooms })))
}

fn invite_link(hub: &Hub, name: &str) -> Result<String, Fail> {
    if hub.google.public_url.is_empty() {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "the hub does not know its public address"));
    }
    let code = random_hex(16);
    let db = hub.db.lock().unwrap();
    db.execute("DELETE FROM invites WHERE name=?1", [name])?;
    db.execute(
        "INSERT INTO invites(code,name,expires) VALUES(?1,?2,?3)",
        params![sha256_hex(&code), name, now() + INVITE_TTL_SECS],
    )?;
    Ok(format!("{}/join#{code}", hub.google.public_url))
}

/// A link to connect the signed-in person's own computer. Joining with it
/// replaces the token of any computer connected before.
async fn connect(State(hub): State<App>, headers: HeaderMap, Json(_): Json<Value>) -> Result<Json<Value>, Fail> {
    let me = signed_in(&hub, &headers)?;
    Ok(Json(json!({ "link": invite_link(&hub, &me.name)? })))
}

fn owner(hub: &Hub, headers: &HeaderMap) -> Result<Me, Fail> {
    let me = signed_in(hub, headers)?;
    if !me.owner {
        return Err(fail(StatusCode::FORBIDDEN, "only the owner can do that"));
    }
    Ok(me)
}

#[derive(Deserialize)]
struct Person {
    name: String,
    #[serde(default)]
    email: String,
}

async fn add(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Result<Json<Value>, Fail> {
    owner(&hub, &headers)?;
    if !valid_name(&q.name) {
        return Err(fail(StatusCode::BAD_REQUEST, "names are 1-24 characters of a-z, 0-9, - or _"));
    }
    if all_users(&hub)?.contains(&q.name) {
        // Already here: only attach the email, never replace their computer.
        if q.email.is_empty() {
            return Err(fail(StatusCode::CONFLICT, "they have already joined; add their email to let them sign in"));
        }
    }
    if !q.email.is_empty() {
        let db = hub.db.lock().unwrap();
        link(&db, &q.name, &q.email, false).map_err(|e| fail(StatusCode::BAD_REQUEST, e.to_string()))?;
    }
    if all_users(&hub)?.contains(&q.name) {
        return Ok(Json(json!({ "link": Value::Null })));
    }
    Ok(Json(json!({ "link": invite_link(&hub, &q.name)? })))
}

async fn remove(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Result<Json<Value>, Fail> {
    if owner(&hub, &headers)?.name == q.name {
        return Err(fail(StatusCode::BAD_REQUEST, "you cannot remove yourself"));
    }
    {
        let db = hub.db.lock().unwrap();
        db.execute("DELETE FROM users WHERE name=?1", [&q.name])?;
        db.execute("DELETE FROM invites WHERE name=?1", [&q.name])?;
        forget(&db, &q.name)?;
        rooms::forget(&db, &q.name)?;
    }
    // Dropping the sender closes their connection straight away.
    hub.conns.lock().unwrap().remove(&q.name);
    Ok(Json(json!({})))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/account", get(|| async { axum::response::Html(include_str!("account.html")) }))
        .route("/api/config", get(config))
        .route("/api/auth/google", post(sign_in))
        .route("/api/auth/logout", post(sign_out))
        .route("/api/me", get(me))
        .route("/api/me/connect", post(connect))
        .route("/api/people/add", post(add))
        .route("/api/people/remove", post(remove))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_gets_in() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch("CREATE TABLE invites(code TEXT PRIMARY KEY, name TEXT NOT NULL, expires INTEGER NOT NULL)").unwrap();
        let go = |sub: &str, email: &str, code: Option<&str>| admit(&db, sub, email, code).unwrap();
        assert_eq!(go("1", "a@x.com", None), None);
        assert_eq!(go("1", "a@x.com", Some("wrong")), None);
        link(&db, "ann", "A@x.com", true).unwrap();
        assert_eq!(go("1", "a@X.com", None).as_deref(), Some("ann"));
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
