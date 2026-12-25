// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Who may do what on this server: roles, the server's rules, people waiting
//! for approval or suspended, and a log of what admins changed.

use super::accounts::signed_in;
use super::*;
use axum::extract::State as Extract;
use serde::Serialize;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Member,
    Admin,
    Owner,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Ok,
    /// Signed up, but an admin has to approve them.
    Waiting,
    Suspended,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Joining {
    /// Anyone with any member's link.
    Open,
    /// The same, but an admin approves each person. An admin's own link needs no approval.
    Approval,
    /// Only admins' links work.
    Admins,
    Closed,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub joining: Joining,
    /// Google accounts allowed to sign up, by the end of their email. Empty allows any.
    pub domains: Vec<String>,
    /// The lowest role that can make rooms.
    pub rooms: Role,
    /// Everyone is everyone's friend, for a team.
    pub everyone: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Rules { joining: Joining::Open, domains: vec![], rooms: Role::Member, everyone: false }
    }
}

pub fn upgrade(db: &Connection) -> rusqlite::Result<()> {
    if db.prepare("SELECT role FROM standing").is_err() {
        // Someone with no row is an ordinary member in good standing.
        db.execute_batch(
            "BEGIN;
             CREATE TABLE standing(name TEXT PRIMARY KEY, role TEXT NOT NULL DEFAULT 'member', state TEXT NOT NULL DEFAULT 'ok');
             INSERT INTO standing(name,role) SELECT name,'owner' FROM accounts WHERE owner;
             COMMIT;",
        )?;
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS gone(name TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS rules(id INTEGER PRIMARY KEY CHECK(id=1), body TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS audit(id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, who TEXT NOT NULL,
             what TEXT NOT NULL, about TEXT NOT NULL);",
    )
}

/// Stored words are only ever written by this program, so an unknown one is damage, not a default.
fn word<T: serde::de::DeserializeOwned>(s: String) -> Result<T> {
    serde_json::from_value(Value::String(s.clone())).with_context(|| format!("the database holds an unknown value, {s:?}"))
}

fn text<T: Serialize>(v: T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

pub fn of(db: &Connection, name: &str) -> Result<(Role, State)> {
    let row: Option<(String, String)> =
        db.query_row("SELECT role,state FROM standing WHERE name=?1", [name], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    Ok(match row {
        Some((role, state)) => (word(role)?, word(state)?),
        None => (Role::Member, State::Ok),
    })
}

pub fn set_role(db: &Connection, name: &str, role: Role) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO standing(name,role) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET role=excluded.role",
        params![name, text(role)],
    )?;
    Ok(())
}

pub fn set_state(db: &Connection, name: &str, state: State) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO standing(name,state) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET state=excluded.state",
        params![name, text(state)],
    )?;
    Ok(())
}

pub fn forget(db: &Connection, name: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM standing WHERE name=?1", [name])?;
    Ok(())
}

/// An error unless this person may use the server at the moment.
pub fn good(state: State) -> Result<(), Fail> {
    match state {
        State::Ok => Ok(()),
        State::Waiting => Err(fail(StatusCode::FORBIDDEN, "an admin of this server has to approve you first")),
        State::Suspended => Err(fail(StatusCode::FORBIDDEN, "an admin has suspended you on this server")),
    }
}

/// Damaged rules are an error, so a server never falls back to letting more people in.
pub fn rules(db: &Connection) -> Result<Rules> {
    let body: Option<String> = db.query_row("SELECT body FROM rules WHERE id=1", [], |r| r.get(0)).optional()?;
    body.map(|b| serde_json::from_str(&b).context("the server's rules are damaged")).unwrap_or(Ok(Rules::default()))
}

fn valid_domain(d: &str) -> bool {
    d.len() <= 253 && d.contains('.') && !d.starts_with('.') && !d.ends_with('.') && d.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

pub fn set_rules(db: &Connection, mut rules: Rules) -> Result<()> {
    rules.domains = rules
        .domains
        .iter()
        .map(|d| d.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|d| !d.is_empty())
        .collect();
    rules.domains.sort();
    rules.domains.dedup();
    if let Some(bad) = rules.domains.iter().find(|d| !valid_domain(d)) {
        bail!("{bad:?} is not an email domain; use one like example.com");
    }
    if rules.domains.len() > 50 {
        bail!("50 email domains at most");
    }
    db.execute(
        "INSERT INTO rules(id,body) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET body=excluded.body",
        [serde_json::to_string(&rules)?],
    )?;
    Ok(())
}

/// Whether someone new may sign up with `inviter`'s link, and whether they then wait for approval.
pub fn admission(db: &Connection, inviter: &str, email: &str) -> Result<State, Fail> {
    let rules = rules(db)?;
    let by_admin = of(db, inviter)?.0 >= Role::Admin;
    let domain = email.rsplit_once('@').map(|(_, d)| d.to_ascii_lowercase()).unwrap_or_default();
    if !rules.domains.is_empty() && !rules.domains.contains(&domain) {
        return Err(fail(StatusCode::FORBIDDEN, "this server only takes certain email addresses, and this one isn't among them"));
    }
    match rules.joining {
        Joining::Open => Ok(State::Ok),
        Joining::Approval if by_admin => Ok(State::Ok),
        Joining::Approval => Ok(State::Waiting),
        Joining::Admins if by_admin => Ok(State::Ok),
        Joining::Admins => Err(fail(StatusCode::FORBIDDEN, "new people need a link from one of this server's admins")),
        Joining::Closed => Err(fail(StatusCode::FORBIDDEN, "this server isn't taking new people at the moment")),
    }
}

/// Whether new people can sign up through this person's link at all.
pub fn can_bring(db: &Connection, role: Role) -> Result<bool> {
    Ok(match rules(db)?.joining {
        Joining::Open | Joining::Approval => true,
        Joining::Admins => role >= Role::Admin,
        Joining::Closed => false,
    })
}

pub fn log(db: &Connection, who: &str, what: &str, about: &str) -> rusqlite::Result<()> {
    db.execute("INSERT INTO audit(ts,who,what,about) VALUES(?1,?2,?3,?4)", params![now(), who, what, about])?;
    db.execute("DELETE FROM audit WHERE id <= (SELECT MAX(id) FROM audit) - 500", [])?;
    Ok(())
}

pub fn exists(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE name=?1 UNION SELECT 1 FROM accounts WHERE name=?1
             UNION SELECT 1 FROM links WHERE name=?1 UNION SELECT 1 FROM invites WHERE name=?1)",
        [name],
        |r| r.get(0),
    )
}

/// Everyone on the server, those invited by name but not here yet included.
pub fn people(db: &Connection) -> Result<Vec<Value>> {
    let rows = db
        .prepare(
            "SELECT p.name, a.email, MIN(IFNULL(a.created,u.created), IFNULL(u.created,a.created)), r.inviter,
                 u.name IS NOT NULL, a.name IS NOT NULL, IFNULL(s.role,'member'), IFNULL(s.state,'ok')
             FROM (SELECT name FROM users UNION SELECT name FROM accounts UNION SELECT name FROM invites WHERE expires>=?1) p
                 LEFT JOIN users u ON u.name=p.name LEFT JOIN accounts a ON a.name=p.name
                 LEFT JOIN referred r ON r.name=p.name LEFT JOIN standing s ON s.name=p.name
             ORDER BY p.name",
        )?
        .query_map([now()], |r| {
            Ok(json!({ "name": r.get::<_, String>(0)?, "email": r.get::<_, Option<String>>(1)?.filter(|e| !e.is_empty()),
                "since": r.get::<_, Option<i64>>(2)?, "inviter": r.get::<_, Option<String>>(3)?,
                "computer": r.get::<_, bool>(4)?, "account": r.get::<_, bool>(5)?,
                "role": r.get::<_, String>(6)?, "state": r.get::<_, String>(7)? }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn owners(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row("SELECT COUNT(*) FROM standing WHERE role='owner'", [], |r| r.get(0))
}

/// The only owner has to hand over before going, or nobody could run the server from the website.
pub fn is_last_owner(db: &Connection, name: &str) -> Result<bool> {
    Ok(of(db, name)?.0 == Role::Owner && owners(db)? == 1)
}

/// The signed-in person, if their role is at least this.
pub fn at_least(hub: &Hub, headers: &HeaderMap, role: Role) -> Result<accounts::Me, Fail> {
    let me = signed_in(hub, headers)?;
    if me.role < role {
        let who = if role == Role::Owner { "the server's owner" } else { "an admin of this server" };
        return Err(fail(StatusCode::FORBIDDEN, format!("only {who} can do that")));
    }
    check_rate(hub, &format!("{} changes", me.name))?;
    Ok(me)
}

/// Admins act on members, and the owner on admins too. Nobody acts on an owner or themselves.
fn target(db: &Connection, me: &accounts::Me, name: &str) -> Result<(Role, State), Fail> {
    if me.name == name {
        return Err(fail(StatusCode::BAD_REQUEST, "you can't do that to yourself"));
    }
    if !exists(db, name)? {
        return Err(fail(StatusCode::NOT_FOUND, "nobody here has that name"));
    }
    let (role, state) = of(db, name)?;
    if role >= me.role {
        return Err(fail(StatusCode::FORBIDDEN, format!("{name} is an {}, so you can't change that", text(role))));
    }
    Ok((role, state))
}

/// Everything the Server page shows.
async fn server(Extract(hub): Extract<App>, headers: HeaderMap) -> Result<Json<Value>, Fail> {
    let me = signed_in(&hub, &headers)?;
    if me.role < Role::Admin {
        return Err(fail(StatusCode::FORBIDDEN, "only an admin of this server can do that"));
    }
    let db = hub.db.lock().unwrap();
    let mut everyone = people(&db)?;
    let reports = people::reports(&db)?;
    let log: Vec<Value> = db
        .prepare("SELECT ts,who,what,about FROM audit ORDER BY id DESC LIMIT 50")?
        .query_map([], |r| {
            Ok(json!({ "ts": r.get::<_, i64>(0)?, "who": r.get::<_, String>(1)?, "what": r.get::<_, String>(2)?, "about": r.get::<_, String>(3)? }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let rules = rules(&db)?;
    drop(db);
    let conns = hub.conns.lock().unwrap();
    for p in &mut everyone {
        p["online"] = json!(p["name"].as_str().is_some_and(|n| conns.contains_key(n)));
    }
    Ok(Json(json!({ "people": everyone, "reports": reports, "rules": rules, "log": log })))
}

#[derive(Deserialize)]
struct SetRole {
    name: String,
    role: Role,
}

async fn role(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<SetRole>) -> Result<Json<Value>, Fail> {
    let me = at_least(&hub, &headers, Role::Owner)?;
    let mut db = hub.db.lock().unwrap();
    let tx = db.transaction()?;
    // An owner can step down, or change another, as long as one is left.
    if !exists(&tx, &q.name)? {
        return Err(fail(StatusCode::NOT_FOUND, "nobody here has that name"));
    }
    if q.role != Role::Member && of(&tx, &q.name)?.1 != State::Ok {
        return Err(fail(StatusCode::BAD_REQUEST, "approve or restore them first"));
    }
    if q.role != Role::Owner && is_last_owner(&tx, &q.name)? {
        return Err(fail(StatusCode::BAD_REQUEST, "make someone else an owner first; the server needs one"));
    }
    set_role(&tx, &q.name, q.role)?;
    log(&tx, &me.name, &format!("made {}", text(q.role)), &q.name)?;
    tx.commit()?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct SetState {
    name: String,
    /// "ok" approves or restores; "suspended" suspends.
    state: State,
}

async fn state(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<SetState>) -> Result<Json<Value>, Fail> {
    let me = at_least(&hub, &headers, Role::Admin)?;
    {
        let db = hub.db.lock().unwrap();
        let (_, before) = target(&db, &me, &q.name)?;
        let what = match (before, q.state) {
            (_, State::Waiting) => return Err(fail(StatusCode::BAD_REQUEST, "the state can be ok or suspended")),
            (State::Waiting, State::Ok) => "approved",
            (_, State::Ok) => "restored",
            (_, State::Suspended) => "suspended",
        };
        set_state(&db, &q.name, q.state)?;
        log(&db, &me.name, what, &q.name)?;
        rooms::push_around(&hub, &db, &q.name)?;
    }
    if q.state == State::Suspended {
        // Dropping the sender closes their connection straight away.
        hub.conns.lock().unwrap().remove(&q.name);
    }
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Person {
    name: String,
}

async fn remove(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<Person>) -> Result<Json<Value>, Fail> {
    let me = at_least(&hub, &headers, Role::Admin)?;
    {
        let mut db = hub.db.lock().unwrap();
        let tx = db.transaction()?;
        target(&tx, &me, &q.name)?;
        people::bar(&tx, &q.name)?;
        let around = people::visible(&tx, &q.name)?;
        remove_everywhere(&tx, &q.name)?;
        log(&tx, &me.name, "removed", &q.name)?;
        tx.commit()?;
        rooms::push(&hub, &db, &around)?;
    }
    hub.conns.lock().unwrap().remove(&q.name);
    Ok(Json(json!({})))
}

/// Takes someone off the server. Messages they sent stay unless the caller deletes them too.
pub fn remove_everywhere(db: &Connection, name: &str) -> Result<usize> {
    let mut gone = db.execute("DELETE FROM users WHERE name=?1", [name])?;
    gone += db.execute("DELETE FROM invites WHERE name=?1", [name])?;
    gone += accounts::forget(db, name)?;
    rooms::forget(db, name)?;
    people::forget(db, name)?;
    friends::forget(db, name)?;
    forget(db, name)?;
    Ok(gone)
}

async fn change_rules(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<Rules>) -> Result<Json<Value>, Fail> {
    let me = at_least(&hub, &headers, Role::Owner)?;
    let db = hub.db.lock().unwrap();
    let before = rules(&db)?;
    set_rules(&db, q).map_err(|e| fail(StatusCode::BAD_REQUEST, e.to_string()))?;
    let after = rules(&db)?;
    if after != before {
        log(&db, &me.name, "changed the rules", "")?;
        rooms::push_all(&hub, &db)?;
    }
    Ok(Json(json!({})))
}

/// A one-time link for someone the admin names, which also works on a server without Google sign-in.
async fn invite(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<Person>) -> Result<Json<Value>, Fail> {
    let me = at_least(&hub, &headers, Role::Admin)?;
    if !valid_name(&q.name) {
        return Err(fail(StatusCode::BAD_REQUEST, "names are 1-24 characters of a-z, 0-9, - or _"));
    }
    let db = hub.db.lock().unwrap();
    if people::taken(&db, &q.name)? {
        return Err(fail(StatusCode::CONFLICT, "that name is taken; choose another"));
    }
    let link = people::personal_link(&hub, &db, &q.name, &me.name)?;
    log(&db, &me.name, "invited", &q.name)?;
    Ok(Json(json!({ "link": link })))
}

#[derive(Deserialize)]
struct Settled {
    id: i64,
}

async fn settle(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<Settled>) -> Result<Json<Value>, Fail> {
    let me = at_least(&hub, &headers, Role::Admin)?;
    let db = hub.db.lock().unwrap();
    let about: Option<String> = db.query_row("DELETE FROM reports WHERE id=?1 RETURNING whom", [q.id], |r| r.get(0)).optional()?;
    if let Some(about) = about {
        log(&db, &me.name, "dismissed a report about", &about)?;
    }
    Ok(Json(json!({})))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/server", get(server))
        .route("/api/server/role", post(role))
        .route("/api/server/state", post(state))
        .route("/api/server/remove", post(remove))
        .route("/api/server/rules", post(change_rules))
        .route("/api/server/invite", post(invite))
        .route("/api/server/settle", post(settle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_decide_who_gets_in() {
        let dir = std::env::temp_dir().join(format!("crosstalk-standing-{}", random_hex(4)));
        let db = open_db(&dir).unwrap();
        for (sub, name) in [("1", "ann"), ("2", "bob")] {
            accounts::create(&db, sub, "x@x.com", name).unwrap();
        }
        set_role(&db, "ann", Role::Admin).unwrap();
        let go = |joining: Joining, domains: &[&str], inviter: &str, email: &str| {
            set_rules(&db, Rules { joining, domains: domains.iter().map(|d| d.to_string()).collect(), ..Default::default() }).unwrap();
            admission(&db, inviter, email).ok()
        };
        use Joining::*;
        assert_eq!(rules(&db).unwrap(), Rules::default());
        assert_eq!(go(Open, &[], "bob", "a@b.com"), Some(State::Ok));
        assert_eq!(go(Approval, &[], "bob", "a@b.com"), Some(State::Waiting));
        assert_eq!(go(Approval, &[], "ann", "a@b.com"), Some(State::Ok));
        assert_eq!(go(Admins, &[], "bob", "a@b.com"), None);
        assert_eq!(go(Admins, &[], "ann", "a@b.com"), Some(State::Ok));
        assert_eq!(go(Closed, &[], "ann", "a@b.com"), None);
        assert_eq!(go(Open, &["@B.com "], "bob", "a@b.com"), Some(State::Ok));
        assert_eq!(go(Open, &["b.com"], "ann", "a@evil-b.com"), None);
        assert_eq!(go(Open, &["b.com"], "ann", "a@b.com.evil.com"), None);
        assert!(set_rules(&db, Rules { domains: vec!["nodot".into()], ..Default::default() }).is_err());
        // Damage never opens the door.
        db.execute("UPDATE rules SET body='{\"joining\":\"whatever\"}'", []).unwrap();
        assert!(admission(&db, "ann", "a@b.com").is_err());
        assert!(!is_last_owner(&db, "ann").unwrap());
        set_role(&db, "ann", Role::Owner).unwrap();
        assert!(is_last_owner(&db, "ann").unwrap());
        drop(db);
        std::fs::remove_dir_all(dir).ok();
    }
}
