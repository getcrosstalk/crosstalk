// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Rooms: a named group of people. A message to "#name" reaches every other
//! member through the same path as a direct one, so bridges need no update.

use super::people::caller;
use super::*;
use serde::Serialize;

pub const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS rooms(name TEXT PRIMARY KEY, owner TEXT NOT NULL, created INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS members(room TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY(room,name));
    CREATE TABLE IF NOT EXISTS used_sessions(name TEXT NOT NULL, session TEXT NOT NULL, room TEXT NOT NULL, PRIMARY KEY(name,session));";

/// Adds each person's own choices to a table made before they existed.
pub fn upgrade(db: &Connection) -> rusqlite::Result<()> {
    if db.prepare("SELECT level FROM members").is_err() {
        db.execute_batch(
            "BEGIN;
             ALTER TABLE members ADD COLUMN session TEXT NOT NULL DEFAULT '';
             ALTER TABLE members ADD COLUMN folder TEXT NOT NULL DEFAULT '';
             ALTER TABLE members ADD COLUMN level TEXT NOT NULL DEFAULT 'chat';
             COMMIT;",
        )?;
    }
    if db.prepare("SELECT part FROM members").is_err() {
        db.execute_batch(
            "BEGIN;
             ALTER TABLE members ADD COLUMN part TEXT NOT NULL DEFAULT 'member';
             ALTER TABLE rooms ADD COLUMN adding TEXT NOT NULL DEFAULT 'member';
             ALTER TABLE rooms ADD COLUMN files TEXT NOT NULL DEFAULT 'member';
             COMMIT;",
        )?;
    }
    if db.prepare("SELECT direct FROM members").is_err() {
        db.execute_batch("ALTER TABLE members ADD COLUMN direct INTEGER NOT NULL DEFAULT 0;")?;
    }
    // Rooms could share a session at first. The first room keeps it.
    db.execute_batch(
        "UPDATE members SET session='', folder='' WHERE session<>''
             AND rowid NOT IN (SELECT MIN(rowid) FROM members WHERE session<>'' GROUP BY name,session);
         INSERT OR IGNORE INTO used_sessions(name,session,room) SELECT name,session,room FROM members WHERE session<>'';",
    )
}

const ROOMS_PER_OWNER: i64 = 20;
const PEOPLE_PER_ROOM: usize = 20;

/// Someone's role in one room. It says nothing about the server or other rooms.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Part {
    /// Reads, and can't send.
    Reader,
    Member,
    /// Also adds and removes people below them.
    Manager,
    Owner,
}

/// A damaged word never lets anyone do more.
fn part(word: String, strictest: Part) -> Part {
    serde_json::from_value(Value::String(word)).unwrap_or(strictest)
}

/// Where someone stands in a room, and the lowest role there that can add people and send files.
pub struct Place {
    pub owner: String,
    pub part: Part,
    pub adding: Part,
    pub files: Part,
}

/// None if they aren't in it.
pub fn place(db: &Connection, room: &str, who: &str) -> rusqlite::Result<Option<Place>> {
    db.query_row(
        "SELECT r.owner,m.part,r.adding,r.files FROM rooms r JOIN members m ON m.room=r.name WHERE r.name=?1 AND m.name=?2",
        [room, who],
        |r| {
            let owner: String = r.get(0)?;
            let part = if owner == who { Part::Owner } else { part(r.get(1)?, Part::Reader) };
            Ok(Place { owner, part, adding: self::part(r.get(2)?, Part::Owner), files: self::part(r.get(3)?, Part::Owner) })
        },
    )
    .optional()
}

/// Whether someone can bring others into a room.
pub fn may_add(db: &Connection, room: &str, who: &str) -> rusqlite::Result<bool> {
    Ok(place(db, room, who)?.is_some_and(|p| p.part >= p.adding))
}

pub struct Room {
    pub name: String,
    pub owner: String,
    pub adding: Part,
    pub files: Part,
    pub members: Vec<Member>,
}

pub struct Member {
    pub name: String,
    pub session: String,
    pub folder: String,
    pub level: Safeguard,
    pub part: Part,
    /// Whether this person's chat here also handles their direct messages. Nobody else is told.
    pub direct: bool,
}

/// The rooms `who` belongs to.
pub fn of(db: &Connection, who: &str) -> rusqlite::Result<Vec<Room>> {
    let mut rooms = db
        .prepare("SELECT r.name,r.owner,r.adding,r.files FROM rooms r JOIN members m ON m.room=r.name WHERE m.name=?1 ORDER BY r.name")?
        .query_map([who], |r| {
            Ok(Room { name: r.get(0)?, owner: r.get(1)?, adding: part(r.get(2)?, Part::Owner), files: part(r.get(3)?, Part::Owner), members: vec![] })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for room in &mut rooms {
        room.members = members(db, &room.name)?;
        for m in room.members.iter_mut().filter(|m| m.name == room.owner) {
            m.part = Part::Owner;
        }
    }
    Ok(rooms)
}

fn members(db: &Connection, room: &str) -> rusqlite::Result<Vec<Member>> {
    db.prepare("SELECT name,session,folder,level,part,direct FROM members WHERE room=?1 ORDER BY name")?
        .query_map([room], |r| {
            let level: String = r.get(3)?;
            Ok(Member { name: r.get(0)?, session: r.get(1)?, folder: r.get(2)?, level: level.parse().unwrap_or_default(), part: part(r.get(4)?, Part::Reader), direct: r.get(5)? })
        })?
        .collect()
}

/// Everyone else in the room, or None if `me` is not in it.
pub fn others(db: &Connection, room: &str, me: &str) -> rusqlite::Result<Option<Vec<String>>> {
    let mut names: Vec<String> = members(db, room)?.into_iter().map(|m| m.name).collect();
    let before = names.len();
    names.retain(|n| n != me);
    Ok((names.len() < before).then_some(names))
}

fn silent(db: &Connection, room: &str) -> rusqlite::Result<bool> {
    db.query_row("SELECT NOT EXISTS(SELECT 1 FROM messages WHERE recipient=?1)", [format!("#{room}")], |r| r.get(0))
}

fn delete(db: &Connection, room: &str) -> rusqlite::Result<()> {
    // A chat that has read this room must not turn up in a later one, even of the same name.
    if silent(db, room)? {
        db.execute("DELETE FROM used_sessions WHERE room=?1", [room])?;
    } else {
        db.execute("UPDATE used_sessions SET room='' WHERE room=?1", [room])?;
    }
    db.execute("DELETE FROM rooms WHERE name=?1", [room])?;
    db.execute("DELETE FROM members WHERE room=?1", [room])?;
    db.execute("DELETE FROM referrals WHERE room=?1", [room])?;
    // Otherwise a later room with the same name would show these to its members.
    db.execute("DELETE FROM messages WHERE recipient=?1", [format!("#{room}")])?;
    Ok(())
}

/// Takes a removed person out of every room, closing the rooms they owned.
pub fn forget(db: &Connection, name: &str) -> rusqlite::Result<()> {
    let owned: Vec<String> =
        db.prepare("SELECT name FROM rooms WHERE owner=?1")?.query_map([name], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for room in owned {
        delete(db, &room)?;
    }
    db.execute("DELETE FROM members WHERE name=?1", [name])?;
    db.execute("DELETE FROM used_sessions WHERE name=?1", [name])?;
    Ok(())
}

#[derive(Deserialize)]
struct Change {
    room: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    members: Vec<String>,
    /// The creator's own choices for a new room.
    #[serde(default)]
    session: String,
    #[serde(default)]
    level: Safeguard,
}

fn refuse(msg: &str) -> Fail {
    fail(StatusCode::BAD_REQUEST, msg)
}

/// `by` can only bring in their own contacts.
pub fn join_room(db: &Connection, room: &str, name: &str, by: &str) -> Result<(), Fail> {
    if !people::visible(db, by)?.iter().any(|n| n == name) {
        return Err(refuse(&format!("you have no friend called {name:?} with a connected computer; add or invite them first")));
    }
    if members(db, room)?.len() >= PEOPLE_PER_ROOM {
        return Err(refuse("a room holds 20 people at most"));
    }
    db.execute("INSERT OR IGNORE INTO members(room,name) VALUES(?1,?2)", [room, name])?;
    Ok(())
}

async fn create(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Change>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?;
    if !valid_name(&q.room) {
        return Err(refuse("room names are 1-24 characters of a-z, 0-9, - or _"));
    }
    let mut db = hub.db.lock().unwrap();
    let tx = db.transaction()?;
    if !standing::of(&tx, &me.name)?.0.may(standing::Can::Rooms) {
        return Err(fail(StatusCode::FORBIDDEN, "your role on this server can't make rooms; ask someone who can to make it and add you"));
    }
    if owned(&tx, &me.name)? >= ROOMS_PER_OWNER {
        return Err(refuse("you have 20 rooms already; close one first"));
    }
    if tx.execute("INSERT OR IGNORE INTO rooms(name,owner,created) VALUES(?1,?2,?3)", params![q.room, me.name, now()])? == 0 {
        return Err(fail(StatusCode::CONFLICT, "that room name is taken"));
    }
    tx.execute("INSERT INTO members(room,name) VALUES(?1,?2)", [&q.room, &me.name])?;
    for name in q.members.iter().filter(|n| **n != me.name) {
        join_room(&tx, &q.room, name, &me.name)?;
    }
    sit(&hub, &tx, &me.name, &q.room, &q.session, me.website.then_some(q.level))?;
    tx.commit()?;
    let mut everyone = q.members;
    everyone.push(me.name);
    push(&hub, &db, &everyone)?;
    Ok(Json(json!({})))
}

fn owned(db: &Connection, who: &str) -> rusqlite::Result<i64> {
    db.query_row("SELECT COUNT(*) FROM rooms WHERE owner=?1", [who], |r| r.get(0))
}

fn here(db: &Connection, room: &str, me: &str) -> Result<Place, Fail> {
    place(db, room, me)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, "you are not in that room"))
}

fn forbid<T>(why: &str) -> Result<T, Fail> {
    Err(fail(StatusCode::FORBIDDEN, why))
}

pub fn who_adds(adding: Part) -> &'static str {
    if adding == Part::Owner { "in this room only its owner can add people" } else { "in this room your role can't add people" }
}

async fn add(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Change>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    let p = here(&db, &q.room, &me.name)?;
    if p.part < p.adding {
        return forbid(who_adds(p.adding));
    }
    join_room(&db, &q.room, &q.name, &me.name)?;
    push(&hub, &db, &[q.name])?;
    Ok(Json(json!({})))
}

/// Owners and managers can remove people below them; anyone else only themselves.
async fn remove(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Change>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    let p = here(&db, &q.room, &me.name)?;
    if q.name == p.owner {
        return Err(refuse("the owner cannot leave; hand the room to someone else first, or close it"));
    }
    if q.name != me.name {
        let theirs = place(&db, &q.room, &q.name)?.map(|t| t.part);
        if p.part < Part::Manager || theirs.is_some_and(|t| t >= p.part) {
            return forbid("your role in this room can't remove them");
        }
    }
    db.execute("DELETE FROM members WHERE room=?1 AND name=?2", [&q.room, &q.name])?;
    waiting::left_room(&db, &q.room, &q.name)?;
    // Someone put out of a room must not come back with a link they saw while in it.
    db.execute("DELETE FROM referrals WHERE room=?1 AND (who=?2 OR ?3)", params![q.room, q.name, q.name != me.name])?;
    push(&hub, &db, &[q.name])?;
    Ok(Json(json!({})))
}

async fn close(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Change>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    if here(&db, &q.room, &me.name)?.part != Part::Owner {
        return forbid("only the room's owner can close it");
    }
    let names: Vec<String> = members(&db, &q.room)?.into_iter().map(|m| m.name).collect();
    delete(&db, &q.room)?;
    push(&hub, &db, &names)?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Control {
    room: String,
    #[serde(default)]
    name: String,
    part: Option<Part>,
    adding: Option<Part>,
    files: Option<Part>,
}

/// Who can do what in a room is for people to decide, so none of it can be changed by an AI.
fn by_hand(hub: &Hub, headers: &HeaderMap) -> Result<String, Fail> {
    let me = caller(hub, headers)?;
    if !me.website {
        return forbid("roles in a room change on the website only");
    }
    Ok(me.name)
}

async fn set_part(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Control>) -> Result<Json<Value>, Fail> {
    let me = by_hand(&hub, &headers)?;
    let part = q.part.ok_or_else(|| refuse("choose a role"))?;
    let db = hub.db.lock().unwrap();
    let mine = here(&db, &q.room, &me)?.part;
    let theirs = place(&db, &q.room, &q.name)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, "they are not in that room"))?.part;
    if mine < Part::Manager || theirs >= mine || part >= mine {
        return forbid("you can only change someone below you, to a role below yours");
    }
    db.execute("UPDATE members SET part=?3 WHERE room=?1 AND name=?2", params![q.room, q.name, standing::text(part)])?;
    Ok(Json(json!({})))
}

async fn set_rules(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Control>) -> Result<Json<Value>, Fail> {
    let me = by_hand(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    let p = here(&db, &q.room, &me)?;
    if p.part != Part::Owner {
        return forbid("only the room's owner can change this");
    }
    let (adding, files) = (q.adding.unwrap_or(p.adding), q.files.unwrap_or(p.files));
    if adding == Part::Reader || files == Part::Reader {
        return Err(refuse("someone who only reads can't do that"));
    }
    db.execute("UPDATE rooms SET adding=?2, files=?3 WHERE name=?1", params![q.room, standing::text(adding), standing::text(files)])?;
    Ok(Json(json!({})))
}

/// The room goes to someone else in it, and whoever had it stays as a manager.
async fn hand_over(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Control>) -> Result<Json<Value>, Fail> {
    let me = by_hand(&hub, &headers)?;
    let mut db = hub.db.lock().unwrap();
    let tx = db.transaction()?;
    if here(&tx, &q.room, &me)?.part != Part::Owner {
        return forbid("only the room's owner can hand it over");
    }
    if q.name == me || place(&tx, &q.room, &q.name)?.is_none() {
        return Err(refuse("choose someone else in the room"));
    }
    if people::hidden(&tx, &me)?.contains(&q.name) || standing::of(&tx, &q.name)?.1 != standing::State::Ok {
        return Err(refuse("they can't take this room at the moment"));
    }
    if owned(&tx, &q.name)? >= ROOMS_PER_OWNER {
        return Err(refuse("they have 20 rooms already"));
    }
    tx.execute("UPDATE rooms SET owner=?2 WHERE name=?1", [&q.room, &q.name])?;
    tx.execute("UPDATE members SET part=CASE name WHEN ?2 THEN 'manager' ELSE 'member' END WHERE room=?1 AND name IN (?2,?3)", [&q.room, &me, &q.name])?;
    tx.commit()?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Choice {
    room: String,
    /// Empty for none.
    session: String,
    /// Taken from the website only, so an AI can never loosen its own limits.
    #[serde(default)]
    level: Option<Safeguard>,
    /// The same goes for letting a room's chat handle direct messages.
    #[serde(default)]
    direct: Option<bool>,
}

/// Which room each of a person's chats has been used for. A closed room is "".
pub fn used(db: &Connection, who: &str) -> rusqlite::Result<HashMap<String, String>> {
    db.prepare("SELECT session,room FROM used_sessions WHERE name=?1")?.query_map([who], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

/// Gives a room one of this person's chats. A chat serves one room for good,
/// because it remembers what it has read there.
fn sit(hub: &Hub, db: &Connection, me: &str, room: &str, session: &str, level: Option<Safeguard>) -> Result<(), Fail> {
    let before: String = db.query_row("SELECT session FROM members WHERE room=?1 AND name=?2", [room, me], |r| r.get(0))?;
    if before != session {
        let mut folder = String::new();
        if !session.is_empty() {
            let conns = hub.conns.lock().unwrap();
            let open = conns.get(me).and_then(|c| c.sessions.iter().find(|s| s.id == session));
            folder = open.ok_or_else(|| fail(StatusCode::GONE, "that chat has closed; choose another"))?.folder.clone();
        }
        match used(db, me)?.get(session).map(String::as_str) {
            Some("") => return Err(refuse("that chat was used by a room that has closed; open a new one")),
            Some(other) if other != room => return Err(refuse(&format!("that chat has been used for {other}; open a new one"))),
            _ => {}
        }
        // Nothing has been said here yet, so the chat being replaced knows nothing.
        if silent(db, room)? {
            db.execute("DELETE FROM used_sessions WHERE name=?1 AND session=?2", [me, &before])?;
        }
        if !session.is_empty() {
            db.execute("INSERT OR IGNORE INTO used_sessions(name,session,room) VALUES(?1,?2,?3)", [me, session, room])?;
        }
        db.execute("UPDATE members SET session=?3, folder=?4 WHERE room=?1 AND name=?2", params![room, me, session, folder])?;
    }
    if let Some(level) = level {
        db.execute("UPDATE members SET level=?3 WHERE room=?1 AND name=?2", params![room, me, level.as_str()])?;
    }
    Ok(())
}

/// Each person sets only their own seat. Their computer applies it, and never
/// allows more than the limit set there.
async fn choose(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Choice>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?;
    let mut db = hub.db.lock().unwrap();
    let tx = db.transaction()?;
    here(&tx, &q.room, &me.name)?;
    sit(&hub, &tx, &me.name, &q.room, &q.session, q.level.filter(|_| me.website))?;
    if let Some(direct) = q.direct.filter(|_| me.website) {
        tx.execute("UPDATE members SET direct=?3 WHERE room=?1 AND name=?2", params![q.room, me.name, direct])?;
    }
    tx.commit()?;
    push(&hub, &db, &[me.name])?;
    Ok(Json(json!({})))
}

/// The frame telling one person's bridge what they chose on the website.
pub fn seats(db: &Connection, who: &str) -> Result<String> {
    let seats: HashMap<String, Seat> = of(db, who)?
        .into_iter()
        .filter_map(|r| {
            let m = r.members.into_iter().find(|m| m.name == who)?;
            Some((r.name, Seat { session: Some(m.session).filter(|s| !s.is_empty()), level: m.level, direct: m.direct }))
        })
        .collect();
    let asked: Vec<Value> = friends::asked(db, who)?.into_iter().map(|r| r["name"].clone()).collect();
    let chosen = people::preferences(db, who)?;
    let background = json!({ "on": chosen.background, "ai": chosen.answerer, "per_hour": chosen.per_hour });
    Ok(json!({ "rooms": seats, "answers": chosen.answers, "background": background,
        "friends": friends::levels(db, who)?, "requests": asked })
    .to_string())
}

/// Called with the database locked, so a newer choice cannot be overtaken by an older one.
pub fn push(hub: &Hub, db: &Connection, names: &[String]) -> Result<()> {
    for name in names {
        let frame = seats(db, name)?;
        if let Some(c) = hub.conns.lock().unwrap().get(name) {
            let _ = c.out.try_send(frame);
        }
    }
    Ok(())
}

/// Tells someone, and everyone who can reach them, that something about them changed.
pub fn push_around(hub: &Hub, db: &Connection, name: &str) -> Result<()> {
    let mut names = people::visible(db, name)?;
    names.push(name.into());
    push(hub, db, &names)
}

pub fn push_all(hub: &Hub, db: &Connection) -> Result<()> {
    let names: Vec<String> = hub.conns.lock().unwrap().keys().cloned().collect();
    push(hub, db, &names)
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/rooms/create", post(create))
        .route("/api/rooms/add", post(add))
        .route("/api/rooms/remove", post(remove))
        .route("/api/rooms/close", post(close))
        .route("/api/rooms/choose", post(choose))
        .route("/api/rooms/part", post(set_part))
        .route("/api/rooms/rules", post(set_rules))
        .route("/api/rooms/owner", post(hand_over))
}
