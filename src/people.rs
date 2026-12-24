//! Who knows whom. People see and reach only their contacts: whoever they
//! invited, whoever invited them, and anyone they share a room with. Blocking
//! hides two people from each other everywhere.

use super::accounts::{self, signed_in};
use super::*;
use std::collections::HashSet;

/// Invites a person can have waiting, and make in a week. The owner has no limit.
const LIVE_INVITES: i64 = 5;
const WEEKLY_INVITES: i64 = 15;
const WEEKLY_REPORTS: i64 = 20;
const WEEK: u64 = 7 * 86_400;

pub fn upgrade(db: &Connection) -> rusqlite::Result<()> {
    if db.prepare("SELECT inviter FROM invites").is_err() {
        db.execute_batch(
            "BEGIN;
             ALTER TABLE invites ADD COLUMN inviter TEXT NOT NULL DEFAULT '';
             ALTER TABLE invites ADD COLUMN room TEXT NOT NULL DEFAULT '';
             COMMIT;",
        )?;
    }
    if db.prepare("SELECT a FROM contacts").is_err() {
        // Everyone could see everyone before contacts existed, so nobody loses a friend.
        db.execute_batch(
            "BEGIN;
             CREATE TABLE contacts(a TEXT NOT NULL, b TEXT NOT NULL, PRIMARY KEY(a,b));
             INSERT INTO contacts SELECT x.name,y.name FROM users x JOIN users y ON x.name<>y.name;
             COMMIT;",
        )?;
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS blocks(who TEXT NOT NULL, whom TEXT NOT NULL, PRIMARY KEY(who,whom));
         CREATE TABLE IF NOT EXISTS invite_log(who TEXT NOT NULL, ts INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS reports(id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, who TEXT NOT NULL,
             whom TEXT NOT NULL, reason TEXT NOT NULL);",
    )
}

pub fn befriend(db: &Connection, a: &str, b: &str) -> rusqlite::Result<()> {
    if a != b {
        db.execute("INSERT OR IGNORE INTO contacts VALUES(?1,?2),(?2,?1)", [a, b])?;
    }
    Ok(())
}

/// Everyone `me` can see and reach.
pub fn visible(db: &Connection, me: &str) -> rusqlite::Result<Vec<String>> {
    db.prepare(
        "SELECT name FROM users WHERE name<>?1
           AND (name IN (SELECT b FROM contacts WHERE a=?1)
                OR name IN (SELECT o.name FROM members o JOIN members m ON m.room=o.room WHERE m.name=?1))
           AND name NOT IN (SELECT whom FROM blocks WHERE who=?1 UNION SELECT who FROM blocks WHERE whom=?1)
         ORDER BY name",
    )?
    .query_map([me], |r| r.get(0))?
    .collect()
}

/// Everyone `me` has blocked or is blocked by.
pub fn hidden(db: &Connection, me: &str) -> rusqlite::Result<HashSet<String>> {
    db.prepare("SELECT whom FROM blocks WHERE who=?1 UNION SELECT who FROM blocks WHERE whom=?1")?
        .query_map([me], |r| r.get(0))?
        .collect()
}

fn names(db: &Connection, sql: &str, me: &str) -> rusqlite::Result<Vec<String>> {
    db.prepare(sql)?.query_map([me], |r| r.get(0))?.collect()
}

pub fn blocked_by(db: &Connection, me: &str) -> rusqlite::Result<Vec<String>> {
    names(db, "SELECT whom FROM blocks WHERE who=?1 ORDER BY whom", me)
}

/// For the owner: people outside their contacts, and what has been reported.
pub fn oversight(db: &Connection, me: &str) -> rusqlite::Result<(Vec<String>, Vec<Value>)> {
    let known = visible(db, me)?;
    let mut others = names(db, "SELECT name FROM users WHERE name<>?1 ORDER BY name", me)?;
    others.retain(|n| !known.contains(n));
    let reports = db
        .prepare("SELECT id,ts,who,whom,reason FROM reports ORDER BY id DESC LIMIT 100")?
        .query_map([], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?, "by": r.get::<_, String>(2)?,
                "about": r.get::<_, String>(3)?, "reason": r.get::<_, String>(4)? }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((others, reports))
}

/// Reports are kept, because they are about conduct and the owner acts on them.
pub fn forget(db: &Connection, name: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM contacts WHERE a=?1 OR b=?1", [name])?;
    db.execute("DELETE FROM blocks WHERE who=?1 OR whom=?1", [name])?;
    db.execute("DELETE FROM invites WHERE inviter=?1", [name])?;
    db.execute("DELETE FROM invite_log WHERE who=?1", [name])?;
    Ok(())
}

/// What an invite leads to once someone uses it: a contact, and perhaps a room.
pub fn welcome(db: &Connection, name: &str, inviter: &str, room: &str) -> Result<(), Fail> {
    if inviter.is_empty() {
        // Made on the server's command line, for a member of the whole group.
        for other in names(db, "SELECT name FROM users WHERE name<>?1", name)? {
            befriend(db, name, &other)?;
        }
        return Ok(());
    }
    befriend(db, name, inviter)?;
    // The inviter may have left the room, or it may have closed or filled up, since.
    if inviter != name && !room.is_empty() && rooms::others(db, room, inviter)?.is_some() {
        let _ = rooms::join_room(db, room, name, inviter);
    }
    Ok(())
}

/// The person behind a request, from their computer or the website.
pub struct Caller {
    pub name: String,
    /// Their own hands, not their AI. Only the website can raise a permission level.
    pub website: bool,
    owner: bool,
}

pub fn caller(hub: &Hub, headers: &HeaderMap) -> Result<Caller, Fail> {
    let caller = if headers.contains_key(header::AUTHORIZATION) {
        Caller { name: user_for(hub, headers)?, website: false, owner: false }
    } else {
        let me = signed_in(hub, headers)?;
        Caller { name: me.name, website: true, owner: me.owner }
    };
    check_rate(hub, &format!("{} changes", caller.name))?;
    Ok(caller)
}

fn insert_invite(db: &Connection, url: &str, name: &str, inviter: &str, room: &str) -> rusqlite::Result<String> {
    let code = random_hex(16);
    db.execute("DELETE FROM invites WHERE name=?1", [name])?;
    db.execute(
        "INSERT INTO invites(code,name,expires,inviter,room) VALUES(?1,?2,?3,?4,?5)",
        params![sha256_hex(&code), name, now() + INVITE_TTL_SECS, inviter, room],
    )?;
    Ok(format!("{url}/join#{code}"))
}

fn public_url(hub: &Hub) -> Result<&str, Fail> {
    match hub.google.public_url.as_str() {
        "" => Err(fail(StatusCode::SERVICE_UNAVAILABLE, "the hub does not know its public address")),
        url => Ok(url),
    }
}

/// A link that connects this person's own computer. It keeps whatever their first invite promised.
pub fn own_link(hub: &Hub, name: &str) -> Result<String, Fail> {
    let url = public_url(hub)?;
    let db = hub.db.lock().unwrap();
    let (inviter, room) = db
        .query_row("SELECT inviter,room FROM invites WHERE name=?1", [name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .optional()?
        .unwrap_or_else(|| (name.to_string(), String::new()));
    Ok(insert_invite(&db, url, name, &inviter, &room)?)
}

#[derive(Deserialize)]
struct Person {
    name: String,
    #[serde(default)]
    email: String,
    /// Puts the new person straight into a room.
    #[serde(default)]
    room: String,
}

async fn invite(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?;
    if !valid_name(&q.name) {
        return Err(fail(StatusCode::BAD_REQUEST, "names are 1-24 characters of a-z, 0-9, - or _"));
    }
    if !q.email.is_empty() && !me.owner {
        return Err(fail(StatusCode::FORBIDDEN, "only the owner can add someone by email"));
    }
    let url = public_url(&hub)?;
    let db = hub.db.lock().unwrap();
    let joined: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM users WHERE name=?1)", [&q.name], |r| r.get(0))?;
    if !q.email.is_empty() {
        accounts::link(&db, &q.name, &q.email, false).map_err(|e| fail(StatusCode::BAD_REQUEST, e.to_string()))?;
        befriend(&db, &me.name, &q.name)?;
        if joined {
            return Ok(Json(json!({ "link": Value::Null })));
        }
    }
    // A name someone has used stays theirs, so a stranger cannot take it over and read their messages.
    let taken: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE name=?1)
             OR EXISTS(SELECT 1 FROM invites WHERE name=?1 AND expires>=?2 AND inviter<>?3)
             OR (NOT ?4 AND (EXISTS(SELECT 1 FROM accounts WHERE name=?1) OR EXISTS(SELECT 1 FROM links WHERE name=?1)
                 OR EXISTS(SELECT 1 FROM messages WHERE sender=?1 OR recipient=?1)))",
        params![q.name, now(), me.name, me.owner],
        |r| r.get(0),
    )?;
    if taken {
        return Err(fail(
            StatusCode::CONFLICT,
            "that name is taken; choose another. Someone who already uses Crosstalk can open a link made for any name, and keeps their own",
        ));
    }
    if !q.room.is_empty() && rooms::others(&db, &q.room, &me.name)?.is_none() {
        return Err(fail(StatusCode::NOT_FOUND, "you are not in that room"));
    }
    if !me.owner {
        let live: i64 = db.query_row(
            "SELECT COUNT(*) FROM invites WHERE inviter=?1 AND name<>?1 AND name<>?2 AND expires>=?3",
            params![me.name, q.name, now()],
            |r| r.get(0),
        )?;
        let week: i64 =
            db.query_row("SELECT COUNT(*) FROM invite_log WHERE who=?1 AND ts>=?2", params![me.name, now() - WEEK], |r| r.get(0))?;
        if live >= LIVE_INVITES || week >= WEEKLY_INVITES {
            return Err(fail(StatusCode::TOO_MANY_REQUESTS, "invite limit reached: 5 waiting at once, and 15 a week"));
        }
        db.execute("INSERT INTO invite_log VALUES(?1,?2)", params![me.name, now()])?;
    }
    Ok(Json(json!({ "link": insert_invite(&db, url, &q.name, &me.name, &q.room)?, "expires_in_days": 7 })))
}

#[derive(Deserialize)]
struct Accept {
    code: String,
}

/// Someone who has already joined opens another person's invite.
async fn accept(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Accept>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?.name;
    let db = hub.db.lock().unwrap();
    let (inviter, room): (String, String) = db
        .query_row(
            "DELETE FROM invites WHERE code=?1 AND expires>=?2 AND inviter NOT IN ('',?3) AND name<>?3
                 AND EXISTS(SELECT 1 FROM users WHERE name=?3) RETURNING inviter,room",
            params![sha256_hex(&q.code), now(), me],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| fail(StatusCode::FORBIDDEN, "this invite is used, expired or your own"))?;
    welcome(&db, &me, &inviter, &room)?;
    rooms::push(&hub, &db, &[me])?;
    Ok(Json(json!({ "contact": inviter, "room": room })))
}

#[derive(Deserialize)]
struct Block {
    name: String,
    #[serde(default)]
    undo: bool,
    /// Also tells the owner, with this explanation.
    #[serde(default)]
    report: Option<String>,
}

async fn block(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Block>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?.name;
    let db = hub.db.lock().unwrap();
    if q.undo {
        db.execute("DELETE FROM blocks WHERE who=?1 AND whom=?2", [&me, &q.name])?;
        return Ok(Json(json!({ "blocked": false })));
    }
    if !visible(&db, &me)?.contains(&q.name) && !blocked_by(&db, &me)?.contains(&q.name) {
        return Err(fail(StatusCode::NOT_FOUND, "you have no contact by that name"));
    }
    if let Some(reason) = q.report.as_deref().map(str::trim) {
        if reason.is_empty() || reason.len() > 2000 {
            return Err(fail(StatusCode::BAD_REQUEST, "say what happened, in up to 2000 characters"));
        }
        let week: i64 = db.query_row("SELECT COUNT(*) FROM reports WHERE who=?1 AND ts>=?2", params![me, now() - WEEK], |r| r.get(0))?;
        if week >= WEEKLY_REPORTS {
            return Err(fail(StatusCode::TOO_MANY_REQUESTS, "report limit reached; try again next week"));
        }
        db.execute("INSERT INTO reports(ts,who,whom,reason) VALUES(?1,?2,?3,?4)", params![now(), me, q.name, reason])?;
    }
    db.execute("INSERT OR IGNORE INTO blocks VALUES(?1,?2)", [&me, &q.name])?;
    Ok(Json(json!({ "blocked": true, "reported": q.report.is_some() })))
}

fn owner(hub: &Hub, headers: &HeaderMap) -> Result<String, Fail> {
    let me = signed_in(hub, headers)?;
    if !me.owner {
        return Err(fail(StatusCode::FORBIDDEN, "only the owner can do that"));
    }
    Ok(me.name)
}

async fn remove(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Result<Json<Value>, Fail> {
    if owner(&hub, &headers)? == q.name {
        return Err(fail(StatusCode::BAD_REQUEST, "you cannot remove yourself"));
    }
    {
        let db = hub.db.lock().unwrap();
        db.execute("DELETE FROM users WHERE name=?1", [&q.name])?;
        db.execute("DELETE FROM invites WHERE name=?1", [&q.name])?;
        accounts::forget(&db, &q.name)?;
        rooms::forget(&db, &q.name)?;
        forget(&db, &q.name)?;
    }
    // Dropping the sender closes their connection straight away.
    hub.conns.lock().unwrap().remove(&q.name);
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Settled {
    id: i64,
}

async fn settle(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Settled>) -> Result<Json<Value>, Fail> {
    owner(&hub, &headers)?;
    hub.db.lock().unwrap().execute("DELETE FROM reports WHERE id=?1", [q.id])?;
    Ok(Json(json!({})))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/people/add", post(invite))
        .route("/api/people/accept", post(accept))
        .route("/api/people/block", post(block))
        .route("/api/people/remove", post(remove))
        .route("/api/reports/settle", post(settle))
}
