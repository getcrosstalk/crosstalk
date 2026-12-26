// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Who knows whom, and how new people arrive. People see and reach only their
//! friends and anyone they share a room with. Blocking hides two people from
//! each other everywhere.

use super::accounts::{self, signed_in};
use super::friends::{self, Asking};
use super::*;
use std::collections::HashSet;

/// New people one person's links can bring in each week. The owner has no limit.
const WEEKLY_SIGN_UPS: i64 = 25;
/// People who join without anyone's link, across the whole server.
const DAILY_STRANGERS: i64 = 100;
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
    if db.prepare("SELECT proof FROM invites").is_err() {
        // The hash of a secret only the right computer has. Empty for invites anyone may use.
        db.execute_batch("ALTER TABLE invites ADD COLUMN proof TEXT NOT NULL DEFAULT ''")?;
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
         DROP TABLE IF EXISTS invite_log;
         CREATE TABLE IF NOT EXISTS referrals(code TEXT PRIMARY KEY, who TEXT NOT NULL, room TEXT NOT NULL,
             made INTEGER NOT NULL, UNIQUE(who,room));
         CREATE TABLE IF NOT EXISTS referred(name TEXT PRIMARY KEY, inviter TEXT NOT NULL, ts INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS barred(sub TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS settings(name TEXT PRIMARY KEY, answers INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS reports(id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, who TEXT NOT NULL,
             whom TEXT NOT NULL, reason TEXT NOT NULL);",
    )
}

pub fn befriend(db: &Connection, a: &str, b: &str) -> rusqlite::Result<()> {
    if a != b {
        db.execute("INSERT OR IGNORE INTO contacts VALUES(?1,?2),(?2,?1)", [a, b])?;
        friends::settle(db, a, b)?;
    }
    Ok(())
}

/// Everyone `me` can see and reach: friends, and people in their rooms.
pub fn visible(db: &Connection, me: &str) -> Result<Vec<String>> {
    reachable(db, me, true)
}

/// Everyone `me` is friends with and can reach.
pub fn friends(db: &Connection, me: &str) -> Result<Vec<String>> {
    reachable(db, me, false)
}

/// Whether or not either has a computer connected.
pub fn are_friends(db: &Connection, a: &str, b: &str) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM contacts WHERE a=?1 AND b=?2)", [a, b], |r| r.get(0))
}

/// Friends who have signed up but have no computer to reach yet.
pub fn without_computer(db: &Connection, me: &str) -> rusqlite::Result<Vec<String>> {
    names(
        db,
        "SELECT b FROM contacts WHERE a=?1 AND b IN (SELECT name FROM accounts) AND b NOT IN (SELECT name FROM users)
             AND b NOT IN (SELECT whom FROM blocks WHERE who=?1 UNION SELECT who FROM blocks WHERE whom=?1)
             AND b NOT IN (SELECT name FROM standing WHERE state<>'ok') ORDER BY b",
        me,
    )
}

fn reachable(db: &Connection, me: &str, rooms: bool) -> Result<Vec<String>> {
    let everyone = standing::rules(db)?.everyone;
    let names = db
        .prepare(
            "SELECT name FROM users WHERE name<>?1
               AND (?2 OR name IN (SELECT b FROM contacts WHERE a=?1)
                    OR ?3 AND name IN (SELECT o.name FROM members o JOIN members m ON m.room=o.room WHERE m.name=?1))
               AND name NOT IN (SELECT whom FROM blocks WHERE who=?1 UNION SELECT who FROM blocks WHERE whom=?1)
               AND name NOT IN (SELECT name FROM standing WHERE state<>'ok')
             ORDER BY name",
        )?
        .query_map(params![me, everyone, rooms], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(names)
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

/// What has been reported, for admins.
pub fn reports(db: &Connection) -> rusqlite::Result<Vec<Value>> {
    db.prepare("SELECT id,ts,who,whom,reason FROM reports ORDER BY id DESC LIMIT 100")?
        .query_map([], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?, "by": r.get::<_, String>(2)?,
                "about": r.get::<_, String>(3)?, "reason": r.get::<_, String>(4)? }))
        })?
        .collect()
}

/// Links work more than once, so without this someone removed could walk straight back in.
pub fn bar(db: &Connection, name: &str) -> rusqlite::Result<()> {
    db.execute("INSERT OR IGNORE INTO barred SELECT sub FROM accounts WHERE name=?1 AND sub NOT LIKE 'local:%'", [name])?;
    Ok(())
}

/// Reports are kept, because they are about conduct and the owner acts on them.
pub fn forget(db: &Connection, name: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM contacts WHERE a=?1 OR b=?1", [name])?;
    db.execute("DELETE FROM blocks WHERE who=?1 OR whom=?1", [name])?;
    db.execute("DELETE FROM invites WHERE inviter=?1", [name])?;
    db.execute("DELETE FROM referrals WHERE who=?1", [name])?;
    db.execute("DELETE FROM settings WHERE name=?1", [name])?;
    db.execute("DELETE FROM referred WHERE name=?1 OR inviter=?1", [name])?;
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
    // The inviter may have left the room or lost the right to add people, or it may have closed or filled up, since.
    if inviter != name && !room.is_empty() && rooms::may_add(db, room, inviter)? {
        let _ = rooms::join_room(db, room, name, inviter);
    }
    Ok(())
}

/// What someone chose under Settings on the website.
pub struct Preferences {
    /// Their AI answers messages without asking them.
    pub answers: bool,
    pub requests: Asking,
    /// People who use their invite link become friends only once they agree.
    pub vet: bool,
    /// Direct messages that no open chat is part of are answered all the same.
    pub background: bool,
    /// The AI tool that does it, or "" for the first that is connected.
    pub answerer: String,
    pub per_hour: u32,
}

pub fn preferences(db: &Connection, name: &str) -> rusqlite::Result<Preferences> {
    let kept = db
        .query_row("SELECT answers,requests,vet,background,answerer,per_hour FROM settings WHERE name=?1", [name], |r| {
            let requests = match r.get::<_, String>(1)?.as_str() {
                "anyone" => Asking::Anyone,
                "known" => Asking::Known,
                _ => Asking::Nobody,
            };
            Ok(Preferences { answers: r.get(0)?, requests, vet: r.get(2)?, background: r.get(3)?, answerer: r.get(4)?, per_hour: r.get(5)? })
        })
        .optional()?;
    let usual = Preferences { answers: true, requests: Asking::Anyone, vet: false, background: true, answerer: String::new(), per_hour: 20 };
    Ok(kept.unwrap_or(usual))
}

#[derive(Deserialize)]
struct Settings {
    answers: Option<bool>,
    requests: Option<Asking>,
    vet: Option<bool>,
    background: Option<bool>,
    answerer: Option<String>,
    per_hour: Option<u32>,
}

/// From the website only, so an AI can't turn off its own user's approval.
async fn settings(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Settings>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?;
    if !me.website {
        return Err(fail(StatusCode::FORBIDDEN, "settings change on the website only"));
    }
    if q.answerer.as_deref().is_some_and(|a| !a.is_empty() && !crate::daemon::ANSWERERS.contains(&a)) || q.per_hour.is_some_and(|n| !(1..=60).contains(&n)) {
        return Err(fail(StatusCode::BAD_REQUEST, "choose one of the options"));
    }
    let db = hub.db.lock().unwrap();
    let old = preferences(&db, &me.name)?;
    db.execute(
        "INSERT INTO settings(name,answers,requests,vet,background,answerer,per_hour) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(name)
             DO UPDATE SET answers=excluded.answers, requests=excluded.requests, vet=excluded.vet, background=excluded.background,
                 answerer=excluded.answerer, per_hour=excluded.per_hour",
        params![
            me.name,
            q.answers.unwrap_or(old.answers),
            q.requests.unwrap_or(old.requests).as_str(),
            q.vet.unwrap_or(old.vet),
            q.background.unwrap_or(old.background),
            q.answerer.unwrap_or(old.answerer),
            q.per_hour.unwrap_or(old.per_hour)
        ],
    )?;
    rooms::push(&hub, &db, &[me.name])?;
    Ok(Json(json!({})))
}

/// The person behind a request, from their computer or the website.
pub struct Caller {
    pub name: String,
    /// Their own hands, not their AI. Only the website can raise a permission level.
    pub website: bool,
}

pub fn caller(hub: &Hub, headers: &HeaderMap) -> Result<Caller, Fail> {
    let caller = if headers.contains_key(header::AUTHORIZATION) {
        Caller { name: user_for(hub, headers)?, website: false }
    } else {
        let me = signed_in(hub, headers)?;
        Caller { name: me.name, website: true }
    };
    check_rate(hub, &format!("{} changes", caller.name))?;
    Ok(caller)
}

/// A one-time link an admin made for someone they named. They become friends.
pub fn personal_link(hub: &Hub, db: &Connection, name: &str, by: &str) -> Result<String, Fail> {
    Ok(insert_invite(db, public_url(hub)?, name, by, "")?)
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
/// With a proof, only the computer that holds the secret behind it can use the link.
pub fn own_link(hub: &Hub, name: &str, proof: &str) -> Result<String, Fail> {
    let url = public_url(hub)?;
    let db = hub.db.lock().unwrap();
    let (inviter, room) = db
        .query_row("SELECT inviter,room FROM invites WHERE name=?1", [name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .optional()?
        .unwrap_or_else(|| (name.to_string(), String::new()));
    let link = insert_invite(&db, url, name, &inviter, &room)?;
    db.execute("UPDATE invites SET proof=?2 WHERE name=?1", [name, proof])?;
    Ok(link)
}

/// A person's reusable sign-up link. One for a room also puts people in it, and lasts a week.
pub fn referral_link(hub: &Hub, db: &Connection, who: &str, room: &str, fresh: bool) -> Result<String, Fail> {
    let url = public_url(hub)?;
    if fresh || !room.is_empty() {
        // An expired room link must not come back to life because someone asked for a new one.
        db.execute(
            "DELETE FROM referrals WHERE who=?1 AND room=?2 AND (?3 OR made<?4)",
            params![who, room, fresh, now() - INVITE_TTL_SECS],
        )?;
    }
    db.execute("INSERT OR IGNORE INTO referrals(code,who,room,made) VALUES(?1,?2,?3,?4)", params![random_hex(8), who, room, now()])?;
    let code: String = db.query_row("SELECT code FROM referrals WHERE who=?1 AND room=?2", [who, room], |r| r.get(0))?;
    Ok(format!("{url}/join#{code}"))
}

/// Whose link this is, and the room it leads to.
pub fn referral(db: &Connection, code: &str) -> rusqlite::Result<Option<(String, String)>> {
    db.query_row(
        "SELECT who,room FROM referrals WHERE code=?1 AND (room='' OR made>=?2)
             AND who NOT IN (SELECT name FROM standing WHERE state<>'ok')",
        params![code, now() - INVITE_TTL_SECS],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Who joined through this person's links, and whether they have connected a computer.
pub fn brought(db: &Connection, who: &str) -> rusqlite::Result<Vec<Value>> {
    db.prepare("SELECT name,EXISTS(SELECT 1 FROM users u WHERE u.name=r.name) FROM referred r WHERE inviter=?1 ORDER BY ts,name")?
        .query_map([who], |r| Ok(json!({ "name": r.get::<_, String>(0)?, "joined": r.get::<_, bool>(1)? })))?
        .collect()
}

pub fn credit(db: &Connection, name: &str, inviter: &str) -> rusqlite::Result<()> {
    if !inviter.is_empty() && inviter != name {
        db.execute("INSERT OR IGNORE INTO referred VALUES(?1,?2,?3)", params![name, inviter, now()])?;
    }
    Ok(())
}

/// A name someone has used stays theirs, so a stranger cannot take it over and read their messages.
pub fn taken(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE name=?1) OR EXISTS(SELECT 1 FROM accounts WHERE name=?1)
             OR EXISTS(SELECT 1 FROM links WHERE name=?1) OR EXISTS(SELECT 1 FROM invites WHERE name=?1 AND expires>=?2)
             OR EXISTS(SELECT 1 FROM messages WHERE sender=?1 OR recipient=?1 OR instr(','||delivered||',', ','||?1||','))
             OR EXISTS(SELECT 1 FROM gone WHERE name=?1)",
        params![name, now()],
        |r| r.get(0),
    )
}

/// A free name to start from. The person can type another before joining.
fn suggest(db: &Connection, first_name: &str) -> rusqlite::Result<String> {
    let mut base: String = first_name.to_lowercase().chars().filter(char::is_ascii_alphanumeric).take(18).collect();
    if base.is_empty() {
        base = "friend".into();
    }
    let mut name = base.clone();
    let mut n = 2;
    while !valid_name(&name) || taken(db, &name)? {
        name = format!("{base}-{n}");
        n += 1;
    }
    Ok(name)
}

/// Someone new, as Google or GitHub describes them. The email address is empty if it wasn't given.
pub struct Newcomer<'a> {
    pub sub: &'a str,
    pub email: &'a str,
    pub first_name: &'a str,
}

pub enum SignUp {
    /// Not one of these links.
    NoLink,
    /// They still have to say what to be called. This name is free.
    NeedsName(String),
    Done,
}

/// Makes an account for someone new, who opened a friend's link or came by themself.
pub fn sign_up(db: &Connection, who: &Newcomer, code: &str, name: Option<&str>) -> Result<SignUp, Fail> {
    let from = referral(db, code)?;
    if from.is_none() && !standing::open_to(db, who.email)? {
        return Ok(SignUp::NoLink);
    }
    if db.query_row("SELECT EXISTS(SELECT 1 FROM barred WHERE sub=?1)", [who.sub], |r| r.get(0))? {
        return Err(fail(StatusCode::FORBIDDEN, "this account was removed from this server"));
    }
    let state = match &from {
        Some((inviter, _)) => {
            let staff = standing::of(db, inviter)?.0.may(standing::Can::Add);
            let week: i64 =
                db.query_row("SELECT COUNT(*) FROM referred WHERE inviter=?1 AND ts>=?2", params![inviter, now() - WEEK], |r| r.get(0))?;
            let state = standing::admission(db, inviter, who.email)?;
            if !staff && week >= WEEKLY_SIGN_UPS {
                return Err(fail(StatusCode::TOO_MANY_REQUESTS, "this link has reached its limit for the week; try again in a few days"));
            }
            state
        }
        None => {
            let today: i64 = db.query_row(
                "SELECT COUNT(*) FROM accounts WHERE created>=?1 AND name NOT IN (SELECT name FROM referred)",
                [now() - WEEK / 7],
                |r| r.get(0),
            )?;
            if today >= DAILY_STRANGERS {
                return Err(fail(StatusCode::TOO_MANY_REQUESTS, "many people have joined today, so sign-up is paused; try again tomorrow, or use a friend's link"));
            }
            standing::State::Ok
        }
    };
    let Some(name) = name else { return Ok(SignUp::NeedsName(suggest(db, who.first_name)?)) };
    if !valid_name(name) {
        return Err(fail(StatusCode::BAD_REQUEST, "names are 1-24 characters of a-z, 0-9, - or _"));
    }
    if taken(db, name)? {
        return Err(fail(StatusCode::CONFLICT, "that name is taken; choose another"));
    }
    accounts::create(db, who.sub, who.email, name)?;
    if state != standing::State::Ok {
        standing::set_state(db, name, state)?;
    }
    if let Some((inviter, room)) = from {
        credit(db, name, &inviter)?;
        arrive(db, name, &inviter, &room)?;
    }
    Ok(SignUp::Done)
}

/// Connects someone to the person whose link they opened. False if that person has to agree first.
fn arrive(db: &Connection, name: &str, inviter: &str, room: &str) -> Result<bool, Fail> {
    let already = are_friends(db, name, inviter)?;
    // A link to a room was made to bring people in, so only someone turned away has to ask there.
    if !already && (friends::turned_away(db, name, inviter)? || room.is_empty() && preferences(db, inviter)?.vet) {
        friends::knock(db, name, inviter)?;
        return Ok(false);
    }
    if db.query_row("SELECT EXISTS(SELECT 1 FROM users WHERE name=?1)", [name], |r| r.get(0))? {
        welcome(db, name, inviter, room)?;
        return Ok(true);
    }
    befriend(db, name, inviter)?;
    // Rooms need a computer, so the room waits on the invite that will connect theirs.
    insert_invite(db, "", name, inviter, room)?;
    Ok(true)
}

#[derive(Deserialize)]
struct Invite {
    #[serde(default)]
    room: String,
    /// Replaces the link, so the old one stops working.
    #[serde(default)]
    fresh: bool,
}

async fn invite(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Invite>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?.name;
    // Nobody could sign up with it.
    if !hub.has_sign_in() {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "this server has no Google or GitHub sign-in, so an admin adds new people by name on the website. To connect with someone already here, send them a friend request"));
    }
    let db = hub.db.lock().unwrap();
    if !standing::can_bring(&db, &standing::of(&db, &me)?.0)? {
        return Err(fail(StatusCode::FORBIDDEN, "your role on this server can't bring in new people. To connect with someone already here, send them a friend request"));
    }
    if !q.room.is_empty() {
        let place = rooms::place(&db, &q.room, &me)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, "you are not in that room"))?;
        if place.part < place.adding {
            return Err(fail(StatusCode::FORBIDDEN, rooms::who_adds(place.adding)));
        }
    }
    let link = referral_link(&hub, &db, &me, &q.room, q.fresh)?;
    Ok(Json(json!({ "link": link, "joined_through_you": brought(&db, &me)?.len() })))
}

/// What a link leads to, for the sign-up page.
async fn look(State(hub): State<App>, Json(q): Json<Accept>) -> Result<Json<Value>, Fail> {
    let db = hub.db.lock().unwrap();
    let (from, room) =
        referral(&db, &q.code)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, "This link no longer works. Ask your friend for a new one."))?;
    Ok(Json(json!({ "display": profiles::of(&db, &from)?.display, "from": from, "room": room })))
}

#[derive(Deserialize)]
struct Accept {
    code: String,
}

/// Someone who has already joined opens another person's invite.
async fn accept(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Accept>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?.name;
    let db = hub.db.lock().unwrap();
    if let Some((inviter, room)) = referral(&db, &q.code)? {
        if inviter == me || hidden(&db, &me)?.contains(&inviter) {
            return Err(fail(StatusCode::FORBIDDEN, "this invite is your own, or no longer works"));
        }
        let friends = arrive(&db, &me, &inviter, &room)?;
        rooms::push(&hub, &db, &[me, inviter.clone()])?;
        return Ok(Json(json!({ "contact": inviter, "room": room, "waiting": !friends })));
    }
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
    rooms::push(&hub, &db, &[me, inviter.clone()])?;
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
        rooms::push(&hub, &db, &[me, q.name])?;
        return Ok(Json(json!({ "blocked": false })));
    }
    // Someone who has only asked to be friends can be blocked too.
    let asked = friends::asked(&db, &me)?.iter().any(|r| r["name"] == q.name.as_str());
    if !asked && !are_friends(&db, &me, &q.name)? && !visible(&db, &me)?.contains(&q.name) && !blocked_by(&db, &me)?.contains(&q.name) {
        return Err(fail(StatusCode::NOT_FOUND, "nobody you can reach has that name"));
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
    friends::settle(&db, &me, &q.name)?;
    waiting::part(&db, &me, &q.name, true)?;
    rooms::push(&hub, &db, &[me, q.name])?;
    Ok(Json(json!({ "blocked": true, "reported": q.report.is_some() })))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/me/settings", post(settings))
        .route("/api/people/add", post(invite))
        .route("/api/people/look", post(look))
        .route("/api/people/accept", post(accept))
        .route("/api/people/block", post(block))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friends_sign_up_with_a_link_and_choose_a_name() {
        let dir = std::env::temp_dir().join(format!("crosstalk-people-{}", random_hex(4)));
        let db = open_db(&dir).unwrap();
        accounts::create(&db, "0", "ann@x.com", "ann").unwrap();
        let link = |code: &str, room: &str, made: u64| {
            db.execute("INSERT INTO referrals VALUES(?1,'ann',?2,?3)", params![code, room, made]).unwrap();
        };
        link("aa", "", 0);
        link("bb", "den", now());
        link("cc", "old", now() - INVITE_TTL_SECS - 1);
        let go = |sub: &str, first_name: &str, code: &str, name: Option<&str>| {
            match sign_up(&db, &Newcomer { sub, email: "a@x.com", first_name }, code, name) {
                Ok(SignUp::Done) => "done".to_string(),
                Ok(SignUp::NoLink) => "no link".into(),
                Ok(SignUp::NeedsName(n)) => n,
                Err(e) => e.0.as_u16().to_string(),
            }
        };
        assert_eq!(go("1", "Sam", "zz", None), "no link");
        assert_eq!(go("1", "Sam", "cc", None), "no link", "a room link runs out");
        assert_eq!(go("1", "Ann", "aa", None), "ann-2");
        assert_eq!(go("1", "\u{674e}", "aa", None), "friend");
        assert_eq!(go("1", "All", "aa", None), "all-2");
        assert_eq!(go("1", "Sam", "aa", Some("ann")), "409");
        assert_eq!(go("1", "Sam", "aa", Some("No Spaces")), "400");
        assert_eq!(go("1", "Sam", "bb", Some("sam")), "done");
        let waiting: String = db.query_row("SELECT room FROM invites WHERE name='sam' AND inviter='ann'", [], |r| r.get(0)).unwrap();
        assert_eq!(waiting, "den");
        assert_eq!(brought(&db, "ann").unwrap(), [json!({ "name": "sam", "joined": false })]);

        db.execute("INSERT INTO barred VALUES('9')", []).unwrap();
        assert_eq!(go("9", "Eve", "aa", Some("eve")), "403");
        for n in 1..WEEKLY_SIGN_UPS {
            assert_eq!(go(&format!("s{n}"), "", "aa", Some(&format!("p{n}"))), "done");
        }
        assert_eq!(go("last", "", "aa", None), "429");
        standing::set_role(&db, "ann", "admin").unwrap();
        assert_eq!(go("last", "", "aa", None), "friend", "an admin has no limit");

        // Where admins approve people, someone new waits, and is seen by nobody until then.
        use standing::{Joining, Rules, State};
        let state = |name: &str| standing::of(&db, name).unwrap().1;
        standing::set_role(&db, "ann", standing::MEMBER).unwrap();
        standing::set_rules(&db, Rules { joining: Joining::Approval, ..Default::default() }).unwrap();
        db.execute("UPDATE referred SET ts=0", []).unwrap();
        assert_eq!(go("w1", "", "aa", Some("wes")), "done");
        db.execute("INSERT INTO users VALUES('ann','1',0),('wes','2',0)", []).unwrap();
        assert_eq!((state("wes"), visible(&db, "ann").unwrap().contains(&"wes".into())), (State::Waiting, false));
        standing::set_state(&db, "wes", State::Ok).unwrap();
        assert!(friends(&db, "ann").unwrap().contains(&"wes".into()));

        // Someone who approves the people using their link gets a request instead of a friend.
        standing::set_rules(&db, Rules::default()).unwrap();
        db.execute("INSERT INTO settings(name,answers,vet) VALUES('ann',1,1)", []).unwrap();
        assert_eq!(go("v1", "", "aa", Some("val")), "done");
        assert_eq!(friends::asked(&db, "ann").unwrap()[0]["name"], "val");
        let promised: i64 = db.query_row("SELECT COUNT(*) FROM invites WHERE name='val'", [], |r| r.get(0)).unwrap();
        assert_eq!((promised, are_friends(&db, "val", "ann").unwrap()), (0, false), "connecting a computer must not make them friends");
        standing::set_state(&db, "ann", State::Suspended).unwrap();
        assert_eq!(go("x1", "", "aa", None), "no link", "a suspended person's link stops working");

        // Where anyone can join, no link is needed, and nobody is connected to a stranger.
        assert_eq!(go("n1", "Nia", "", Some("nia")), "no link");
        standing::set_rules(&db, Rules { joining: Joining::Anyone, ..Default::default() }).unwrap();
        assert_eq!(go("n1", "Nia", "", None), "nia");
        assert_eq!(go("n1", "Nia", "", Some("nia")), "done");
        assert_eq!((state("nia"), friends(&db, "nia").unwrap().len(), visible(&db, "nia").unwrap().len()), (State::Ok, 0, 0));
        assert_eq!(go("9", "Eve", "", Some("eve")), "403", "someone removed stays out");
        db.execute("UPDATE accounts SET created=0", []).unwrap();
        for n in 0..DAILY_STRANGERS {
            assert_eq!(go(&format!("d{n}"), "", "", Some(&format!("d{n}"))), "done");
        }
        assert_eq!(go("late", "", "", None), "429");
        standing::set_state(&db, "ann", State::Ok).unwrap();
        assert_eq!(go("late", "", "aa", None), "friend", "a friend's link still works then");
        drop(db);
        std::fs::remove_dir_all(dir).ok();
    }
}
