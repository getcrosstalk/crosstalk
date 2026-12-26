// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Who may do what on this server: roles and their permissions, the server's rules,
//! people waiting for approval or suspended, and a log of what was changed.

use super::accounts::signed_in;
use super::*;
use axum::extract::State as Extract;
use serde::Serialize;
use std::collections::BTreeSet;

/// One thing a role can allow. From `Add` on they are about running the server.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Can {
    /// Make rooms.
    Rooms,
    /// Bring in new people with their own link.
    Invite,
    /// Send direct messages, outside rooms.
    Direct,
    /// Send files.
    Files,
    /// Add people by name, and approve those who are waiting.
    Add,
    Suspend,
    Remove,
    Reports,
    Rules,
    /// Give people a role that can do less than their own.
    Roles,
}

const EVERYDAY: [Can; 4] = [Can::Rooms, Can::Invite, Can::Direct, Can::Files];
const STAFF: [Can; 6] = [Can::Add, Can::Suspend, Can::Remove, Can::Reports, Can::Rules, Can::Roles];

pub const OWNER: &str = "owner";
pub const MEMBER: &str = "member";
const ADMIN: &str = "admin";
const MOST_ROLES: i64 = 20;

/// A role is known by its name. Owner is built in, can do everything and never changes.
#[derive(Clone, PartialEq, Debug)]
pub struct Role {
    pub name: String,
    pub can: BTreeSet<Can>,
}

impl Role {
    fn owner() -> Self {
        Role { name: OWNER.into(), can: EVERYDAY.into_iter().chain(STAFF).collect() }
    }

    pub fn is_owner(&self) -> bool {
        self.name == OWNER
    }

    pub fn may(&self, what: Can) -> bool {
        self.can.contains(&what)
    }

    pub fn everyday(&self) -> Vec<Can> {
        self.can.iter().copied().filter(|c| *c < Can::Add).collect()
    }

    fn staff(&self) -> BTreeSet<Can> {
        self.can.iter().copied().filter(|c| *c >= Can::Add).collect()
    }

    /// Whether it has any part in running the server.
    pub fn runs(&self) -> bool {
        !self.staff().is_empty()
    }

    /// Whether this role can do everything the other can to run the server, and more. Only then
    /// may someone act on the other's holders or hand it out, so nobody can touch an equal.
    fn above(&self, other: &Role) -> bool {
        let (mine, theirs) = (self.staff(), other.staff());
        !other.is_owner() && (self.is_owner() || theirs.is_subset(&mine) && theirs != mine)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Ok,
    /// Signed up, but someone who can add people has to approve them.
    Waiting,
    Suspended,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Joining {
    /// Anyone who signs in with Google or GitHub, with or without a link.
    Anyone,
    /// Anyone with the link of someone whose role can bring people in.
    Open,
    /// The same, but someone who can add people approves each. Their own links need no approval.
    Approval,
    /// Only the links of those who can add people work.
    Admins,
    Closed,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub joining: Joining,
    /// Google accounts allowed to sign up, by the end of their email. Empty allows any.
    pub domains: Vec<String>,
    /// Everyone is everyone's friend, for a team.
    pub everyone: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Rules { joining: Joining::Open, domains: vec![], everyone: false }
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
    )?;
    if db.prepare("SELECT can FROM roles").is_err() {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch("CREATE TABLE roles(name TEXT PRIMARY KEY COLLATE NOCASE, can TEXT NOT NULL);")?;
        let mut member: BTreeSet<Can> = EVERYDAY.into();
        let mut admin: BTreeSet<Can> = EVERYDAY.into_iter().chain([Can::Add, Can::Suspend, Can::Remove, Can::Reports]).collect();
        // Who can make rooms was a rule before roles had permissions. Damaged rules stay as they
        // are, and are refused when read.
        let body: Option<String> = tx.query_row("SELECT body FROM rules WHERE id=1", [], |r| r.get(0)).optional()?;
        if let Some(Ok(Value::Object(mut rules))) = body.map(|b| serde_json::from_str(&b)) {
            let lowest = rules.remove("rooms");
            if lowest.as_ref().is_some_and(|r| r != MEMBER) {
                member.remove(&Can::Rooms);
            }
            if lowest.is_some_and(|r| r == OWNER) {
                admin.remove(&Can::Rooms);
            }
            tx.execute("UPDATE rules SET body=?1 WHERE id=1", [Value::Object(rules).to_string()])?;
        }
        for (name, can) in [(MEMBER, member), (ADMIN, admin)] {
            tx.execute("INSERT INTO roles(name,can) VALUES(?1,?2)", params![name, json!(can).to_string()])?;
        }
        tx.commit()?;
    }
    Ok(())
}

fn role_from(name: String, can: String) -> Result<Role> {
    let can = serde_json::from_str(&can).with_context(|| format!("the role {name:?} is damaged"))?;
    Ok(Role { name, can })
}

pub fn role_named(db: &Connection, name: &str) -> Result<Option<Role>> {
    if name == OWNER {
        return Ok(Some(Role::owner()));
    }
    let row: Option<(String, String)> =
        db.query_row("SELECT name,can FROM roles WHERE name=?1", [name], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    row.map(|(name, can)| role_from(name, can)).transpose()
}

/// Every role, from the owner down to members, with how many people have each.
pub fn roles(db: &Connection) -> Result<Vec<(Role, i64)>> {
    let rows: Vec<(String, String)> = db
        .prepare("SELECT name,can FROM roles ORDER BY name='admin' DESC, name='member', name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut all = vec![Role::owner()];
    for (name, can) in rows {
        all.push(role_from(name, can)?);
    }
    let people = people(db)?;
    Ok(all.into_iter().map(|r| {
        let n = people.iter().filter(|p| p["role"] == r.name.as_str()).count() as i64;
        (r, n)
    }).collect())
}

fn valid_role_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 24 && name.trim() == name && name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-')
}

/// Makes a role, or changes what one can do.
pub fn define(db: &Connection, name: &str, can: BTreeSet<Can>, new: bool) -> Result<()> {
    // Names ignore capitals, so what follows goes by the stored one.
    let old = role_named(db, name)?.map(|r| r.name);
    if name.eq_ignore_ascii_case(OWNER) {
        bail!("an owner can always do everything");
    }
    if new {
        if !valid_role_name(name) {
            bail!("role names are 1-24 letters, numbers, spaces or -");
        }
        if old.is_some() {
            bail!("there is already a role called {name}");
        }
        if db.query_row("SELECT COUNT(*) FROM roles", [], |r| r.get::<_, i64>(0))? >= MOST_ROLES {
            bail!("{MOST_ROLES} roles at most; delete one first");
        }
    } else if old.is_none() {
        bail!("there is no role called {name}");
    }
    let name = old.as_deref().unwrap_or(name);
    if name == MEMBER && can.iter().any(|c| *c >= Can::Add) {
        bail!("everyone new is a member, so make a separate role for running the server");
    }
    db.execute(
        "INSERT INTO roles(name,can) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET can=excluded.can",
        params![name, json!(can).to_string()],
    )?;
    Ok(())
}

/// Whoever has it becomes a member.
pub fn delete_role(db: &Connection, name: &str) -> Result<()> {
    if [OWNER, ADMIN, MEMBER].iter().any(|n| name.eq_ignore_ascii_case(n)) {
        bail!("that role is built in");
    }
    if db.execute("DELETE FROM roles WHERE name=?1", [name])? == 0 {
        bail!("there is no role called {name}");
    }
    db.execute("UPDATE standing SET role=?2 WHERE role=?1 COLLATE NOCASE", [name, MEMBER])?;
    Ok(())
}

/// Stored words are only ever written by this program, so an unknown one is damage, not a default.
pub fn word<T: serde::de::DeserializeOwned>(s: String) -> Result<T> {
    serde_json::from_value(Value::String(s.clone())).with_context(|| format!("the database holds an unknown value, {s:?}"))
}

pub fn text<T: Serialize>(v: T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

pub fn of(db: &Connection, name: &str) -> Result<(Role, State)> {
    let row: Option<(String, String)> =
        db.query_row("SELECT role,state FROM standing WHERE name=?1", [name], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let (role, state) = match row {
        Some((role, state)) => (role, word(state)?),
        None => (MEMBER.into(), State::Ok),
    };
    let role = role_named(db, &role)?.with_context(|| format!("{name} has an unknown role, {role:?}"))?;
    Ok((role, state))
}

pub fn set_role(db: &Connection, name: &str, role: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO standing(name,role) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET role=excluded.role",
        params![name, role],
    )?;
    Ok(())
}

pub fn set_state(db: &Connection, name: &str, state: State) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO standing(name,state) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET state=excluded.state",
        params![name, text(state)],
    )?;
    if state != State::Ok {
        waiting::forget(db, name)?;
    }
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
    if rules.joining == Joining::Anyone && rules.everyone && rules.domains.is_empty() {
        bail!("strangers could then reach everyone here. Allow only your own email domains first, or connect friends only");
    }
    db.execute(
        "INSERT INTO rules(id,body) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET body=excluded.body",
        [serde_json::to_string(&rules)?],
    )?;
    Ok(())
}

fn welcomes(rules: &Rules, email: &str) -> Result<(), Fail> {
    let domain = email.rsplit_once('@').map(|(_, d)| d.to_ascii_lowercase()).unwrap_or_default();
    if !rules.domains.is_empty() && !rules.domains.contains(&domain) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            match email {
                "" => "this server only takes certain email addresses, so join with Google instead",
                _ => "this server only takes certain email addresses, and this one isn't among them",
            },
        ));
    }
    Ok(())
}

/// Whether someone may sign up without anybody's link.
pub fn open_to(db: &Connection, email: &str) -> Result<bool, Fail> {
    let rules = rules(db)?;
    if rules.joining != Joining::Anyone {
        return Ok(false);
    }
    welcomes(&rules, email)?;
    Ok(true)
}

/// Whether someone new may sign up with `inviter`'s link, and whether they then wait for approval.
pub fn admission(db: &Connection, inviter: &str, email: &str) -> Result<State, Fail> {
    let rules = rules(db)?;
    let role = of(db, inviter)?.0;
    welcomes(&rules, email)?;
    if !can_bring(db, &role)? {
        return Err(fail(
            StatusCode::FORBIDDEN,
            match rules.joining {
                Joining::Closed => "this server isn't taking new people at the moment",
                _ => "new people need a link from someone who can add people to this server",
            },
        ));
    }
    Ok(if rules.joining == Joining::Approval && !role.may(Can::Add) { State::Waiting } else { State::Ok })
}

/// Whether new people can sign up through this person's link at all.
pub fn can_bring(db: &Connection, role: &Role) -> Result<bool> {
    Ok(match rules(db)?.joining {
        Joining::Anyone | Joining::Open | Joining::Approval => role.may(Can::Invite) || role.may(Can::Add),
        Joining::Admins => role.may(Can::Add),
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
            "SELECT p.name, IFNULL(NULLIF(a.email,''),(SELECT login||' on GitHub' FROM logins WHERE sub=a.sub)), MIN(IFNULL(a.created,u.created), IFNULL(u.created,a.created)), r.inviter,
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

/// The only owner has to hand over before going, or nobody could run the server from the website.
pub fn is_last_owner(db: &Connection, name: &str) -> Result<bool> {
    let others: i64 =
        db.query_row("SELECT COUNT(*) FROM standing WHERE role='owner' AND state='ok' AND name<>?1", [name], |r| r.get(0))?;
    Ok(of(db, name)?.0.is_owner() && others == 0)
}

/// The signed-in person, if they have a part in running this server from the website.
fn staff(hub: &Hub, headers: &HeaderMap) -> Result<accounts::Me, Fail> {
    if hub.hosted {
        return Err(fail(StatusCode::NOT_FOUND, "this server is run from its command line"));
    }
    let me = signed_in(hub, headers)?;
    if !me.role.runs() {
        return Err(fail(StatusCode::FORBIDDEN, "your role on this server can't do that"));
    }
    Ok(me)
}

/// The same, for a change.
fn allowed(hub: &Hub, headers: &HeaderMap, what: Can) -> Result<accounts::Me, Fail> {
    let me = staff(hub, headers)?;
    need(&me, what)?;
    check_rate(hub, &format!("{} changes", me.name))?;
    Ok(me)
}

fn need(me: &accounts::Me, what: Can) -> Result<(), Fail> {
    match me.role.may(what) {
        true => Ok(()),
        false => Err(fail(StatusCode::FORBIDDEN, "your role on this server can't do that")),
    }
}

/// Someone this person may act on: never an equal, an owner or themselves.
fn target(db: &Connection, me: &accounts::Me, name: &str) -> Result<(Role, State), Fail> {
    if me.name == name {
        return Err(fail(StatusCode::BAD_REQUEST, "you can't do that to yourself"));
    }
    if !exists(db, name)? {
        return Err(fail(StatusCode::NOT_FOUND, "nobody here has that name"));
    }
    let (role, state) = of(db, name)?;
    if !me.role.above(&role) {
        return Err(fail(StatusCode::FORBIDDEN, format!("{name}'s role ({}) isn't below yours, so you can't change that", role.name)));
    }
    Ok((role, state))
}

/// Everything the Server page shows.
async fn server(Extract(hub): Extract<App>, headers: HeaderMap) -> Result<Json<Value>, Fail> {
    let me = staff(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    let mut everyone = people(&db)?;
    let roles = roles(&db)?;
    // Emails are for those who decide who is here.
    let emails = [Can::Add, Can::Suspend, Can::Remove, Can::Roles].into_iter().any(|c| me.role.may(c));
    for p in &mut everyone {
        let name = p["name"].as_str().unwrap_or_default().to_string();
        p["profile"] = json!(profiles::brief(&db, &name)?);
        p["below"] = json!(name != me.name && roles.iter().any(|(r, _)| p["role"] == r.name.as_str() && me.role.above(r)));
        if !emails {
            p["email"] = Value::Null;
        }
    }
    let roles: Vec<Value> = roles
        .iter()
        .map(|(r, n)| json!({ "name": r.name, "can": r.can, "people": n, "below": me.role.is_owner() || me.role.above(r) }))
        .collect();
    let reports = if me.role.may(Can::Reports) { people::reports(&db)? } else { vec![] };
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
    Ok(Json(json!({ "people": everyone, "reports": reports, "rules": rules, "roles": roles, "can": me.role.can, "log": log })))
}

#[derive(Deserialize)]
struct SetRole {
    name: String,
    role: String,
}

async fn role(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<SetRole>) -> Result<Json<Value>, Fail> {
    let me = allowed(&hub, &headers, Can::Roles)?;
    let mut db = hub.db.lock().unwrap();
    let tx = db.transaction()?;
    let role = role_named(&tx, &q.role)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("there is no role called {}", q.role)))?;
    // An owner can step down, or change another, as long as one is left.
    if !exists(&tx, &q.name)? {
        return Err(fail(StatusCode::NOT_FOUND, "nobody here has that name"));
    }
    if !me.role.is_owner() {
        target(&tx, &me, &q.name)?;
        if !me.role.above(&role) {
            return Err(fail(StatusCode::FORBIDDEN, "you can only give a role that can do less than yours"));
        }
    }
    if role.name != MEMBER && of(&tx, &q.name)?.1 != State::Ok {
        return Err(fail(StatusCode::BAD_REQUEST, "approve or restore them first"));
    }
    if !role.is_owner() && is_last_owner(&tx, &q.name)? {
        return Err(fail(StatusCode::BAD_REQUEST, "make someone else an owner first; the server needs one"));
    }
    set_role(&tx, &q.name, &role.name)?;
    log(&tx, &me.name, &format!("made {}", role.name), &q.name)?;
    tx.commit()?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Define {
    name: String,
    #[serde(default)]
    can: BTreeSet<Can>,
    #[serde(default)]
    new: bool,
    #[serde(default)]
    delete: bool,
}

/// What roles can do is for owners alone: anyone else could give themselves more.
async fn change_role(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<Define>) -> Result<Json<Value>, Fail> {
    let me = allowed(&hub, &headers, Can::Roles)?;
    if !me.role.is_owner() {
        return Err(fail(StatusCode::FORBIDDEN, "only an owner can change what roles can do"));
    }
    let mut db = hub.db.lock().unwrap();
    let tx = db.transaction()?;
    let done = if q.delete { delete_role(&tx, &q.name) } else { define(&tx, &q.name, q.can, q.new) };
    done.map_err(|e| fail(StatusCode::BAD_REQUEST, e.to_string()))?;
    log(&tx, &me.name, if q.delete { "deleted the role" } else if q.new { "added the role" } else { "changed the role" }, &q.name)?;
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
    let me = staff(&hub, &headers)?;
    check_rate(&hub, &format!("{} changes", me.name))?;
    {
        let db = hub.db.lock().unwrap();
        let (_, before) = target(&db, &me, &q.name)?;
        need(&me, if before == State::Waiting && q.state == State::Ok { Can::Add } else { Can::Suspend })?;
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
    let me = staff(&hub, &headers)?;
    check_rate(&hub, &format!("{} changes", me.name))?;
    {
        let mut db = hub.db.lock().unwrap();
        let tx = db.transaction()?;
        let (_, before) = target(&tx, &me, &q.name)?;
        // Whoever can approve someone waiting can turn them away.
        if !(before == State::Waiting && me.role.may(Can::Add)) {
            need(&me, Can::Remove)?;
        }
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
    profiles::forget(db, name)?;
    waiting::forget(db, name)?;
    github::forget(db, name)?;
    forget(db, name)?;
    Ok(gone)
}

async fn change_rules(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<Rules>) -> Result<Json<Value>, Fail> {
    let me = allowed(&hub, &headers, Can::Rules)?;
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

/// A one-time link for someone they name, which also works on a server without Google or GitHub sign-in.
async fn invite(Extract(hub): Extract<App>, headers: HeaderMap, Json(q): Json<Person>) -> Result<Json<Value>, Fail> {
    let me = allowed(&hub, &headers, Can::Add)?;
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
    let me = allowed(&hub, &headers, Can::Reports)?;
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
        .route("/api/server/roles", post(change_role))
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
        set_role(&db, "ann", ADMIN).unwrap();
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
        assert_eq!(go(Anyone, &[], "bob", "a@b.com"), Some(State::Ok));
        assert!(open_to(&db, "a@b.com").ok().unwrap());
        assert_eq!(go(Anyone, &["b.com"], "bob", "a@c.com"), None);
        assert!(open_to(&db, "a@b.com").ok().unwrap() && open_to(&db, "a@c.com").is_err());
        let team = |domains: Vec<String>| set_rules(&db, Rules { joining: Anyone, everyone: true, domains });
        assert!(team(vec![]).is_err(), "strangers must not be connected to everyone");
        assert!(team(vec!["b.com".into()]).is_ok());
        for joining in [Open, Approval, Admins, Closed] {
            go(joining, &[], "ann", "a@b.com");
            assert!(!open_to(&db, "a@b.com").ok().unwrap());
        }
        // Damage never opens the door.
        db.execute("UPDATE rules SET body='{\"joining\":\"whatever\"}'", []).unwrap();
        assert!(admission(&db, "ann", "a@b.com").is_err() && open_to(&db, "a@b.com").is_err());
        assert!(!is_last_owner(&db, "ann").unwrap());
        set_role(&db, "ann", OWNER).unwrap();
        assert!(is_last_owner(&db, "ann").unwrap());
        drop(db);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn roles_carry_over_and_nobody_touches_an_equal() {
        let dir = std::env::temp_dir().join(format!("crosstalk-roles-{}", random_hex(4)));
        let db = open_db(&dir).unwrap();
        // As a server from before permissions left it.
        db.execute_batch(
            r#"DROP TABLE roles; INSERT INTO rules VALUES(1,'{"joining":"approval","domains":[],"rooms":"admin","everyone":true}');
               INSERT INTO standing(name,role) VALUES('ann','owner'),('bob','admin');"#,
        )
        .unwrap();
        upgrade(&db).unwrap();
        upgrade(&db).unwrap();
        assert_eq!(rules(&db).unwrap(), Rules { joining: Joining::Approval, domains: vec![], everyone: true });
        let role = |n: &str| of(&db, n).unwrap().0;
        assert!(role("ann").is_owner() && role("bob").may(Can::Rooms) && role("bob").may(Can::Remove) && !role("bob").may(Can::Rules));
        assert!(!role("cat").may(Can::Rooms) && role("cat").may(Can::Direct) && !role("cat").runs());

        define(&db, "Greeter", [Can::Add].into(), true).unwrap();
        define(&db, "Judge", [Can::Reports, Can::Rules].into(), true).unwrap();
        let named = |n: &str| role_named(&db, n).unwrap().unwrap();
        assert!(named(OWNER).above(&named(ADMIN)) && !named(OWNER).above(&named(OWNER)));
        assert!(named(ADMIN).above(&named("Greeter")) && !named("Greeter").above(&named(ADMIN)) && !named(ADMIN).above(&named(ADMIN)));
        assert!(!named(ADMIN).above(&named("Judge")) && !named("Judge").above(&named("Greeter")));
        assert!(named("Greeter").above(&named(MEMBER)) && !named(MEMBER).above(&named(MEMBER)));

        assert!(define(&db, "greeter", [].into(), true).is_err(), "the same name in other letters");
        assert!(define(&db, "Owner", [].into(), true).is_err() && define(&db, OWNER, [].into(), false).is_err());
        assert!(define(&db, MEMBER, [Can::Remove].into(), false).is_err() && define(&db, "Member", [Can::Remove].into(), false).is_err());
        assert!(define(&db, "<b>", [].into(), true).is_err() && define(&db, "nope", [].into(), false).is_err());
        assert!(delete_role(&db, ADMIN).is_err() && delete_role(&db, "Admin").is_err());
        set_role(&db, "cat", "Greeter").unwrap();
        delete_role(&db, "Greeter").unwrap();
        assert_eq!(role("cat").name, MEMBER);
        // A role that has gone missing is damage, never a way to more.
        set_role(&db, "cat", "Greeter").unwrap();
        assert!(of(&db, "cat").is_err());
        drop(db);
        std::fs::remove_dir_all(dir).ok();
    }
}
