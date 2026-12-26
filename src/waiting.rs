// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Messages on their way: kept for each person until their computer has them.

use super::*;

/// How long a message waits for someone who is offline. One with a file waits only as long as the file is kept.
const KEEP: u64 = 30 * 86_400;
/// The most that waits for one person, in all and from any one sender, so nobody can fill up someone else's.
const EACH: i64 = 200;
const FROM_ONE: i64 = 50;

pub fn upgrade(db: &Connection) -> rusqlite::Result<()> {
    // `state` is "new" (its sender is still being answered), "waiting" (the sender was told it waits), or what the
    // sender is yet to hear about one that waited: "arrived" or "expired". A row is gone once there is nothing left to do.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS waiting(message INTEGER NOT NULL, name TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'new',
             PRIMARY KEY(message,name)) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS waiting_for ON waiting(name);
         CREATE TRIGGER IF NOT EXISTS waiting_gone AFTER DELETE ON messages BEGIN DELETE FROM waiting WHERE message=OLD.id; END;",
    )
}

/// The server stopped before it could answer these senders.
pub fn restart(db: &Connection) -> rusqlite::Result<usize> {
    db.execute("UPDATE waiting SET state='waiting' WHERE state='new'", [])
}

fn lasts(file: bool) -> u64 {
    let most = if file { FILE_TTL_SECS } else { KEEP };
    keep_days().map_or(most, |days| most.min(days * 86_400))
}

/// Whether there is space for one more message from `from` to `to`.
fn space(db: &Connection, from: &str, to: &str) -> rusqlite::Result<bool> {
    let (all, theirs): (i64, i64) = db.query_row(
        "SELECT COUNT(*), COALESCE(SUM(m.sender=?2),0) FROM waiting w JOIN messages m ON m.id=w.message
         WHERE w.name=?1 AND w.state IN ('new','waiting')",
        [to, from],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(all < EACH && theirs < FROM_ONE)
}

/// Who a message can wait for, and who has no space for it.
pub fn split(db: &Connection, from: &str, names: Vec<String>) -> rusqlite::Result<(Vec<String>, Vec<String>)> {
    let (mut fits, mut full) = (vec![], vec![]);
    for name in names {
        if space(db, from, &name)? { fits.push(name) } else { full.push(name) }
    }
    Ok((fits, full))
}

pub fn add(db: &Connection, id: i64, name: &str) -> rusqlite::Result<()> {
    db.execute("INSERT INTO waiting(message,name) VALUES(?1,?2)", params![id, name])?;
    Ok(())
}

/// Whether `me` would still accept this message, however long ago it was sent.
fn wanted(db: &Connection, me: &str, from: &str, to: &str) -> Result<bool> {
    if standing::of(db, from)?.1 != standing::State::Ok || people::hidden(db, me)?.contains(from) {
        return Ok(false);
    }
    if let Some(room) = to.strip_prefix('#') {
        return Ok(rooms::place(db, room, me)?.is_some());
    }
    Ok(standing::rules(db)?.everyone
        || people::are_friends(db, me, from)?
        || db.query_row("SELECT EXISTS(SELECT 1 FROM members a JOIN members b ON a.room=b.room WHERE a.name=?1 AND b.name=?2)", [me, from], |r| r.get(0))?)
}

/// The oldest message for this person that can go now, and whether another follows it. A sender in `held` is passed
/// over, with everything else they sent, so messages from one person always arrive in order.
pub fn next(db: &Connection, me: &str, held: &HashMap<String, Instant>) -> Result<Option<(Msg, bool)>> {
    let rows: Vec<(i64, u64, String, String, bool)> = db
        .prepare(
            "SELECT m.id,m.ts,m.sender,m.recipient,m.file_id IS NOT NULL FROM waiting w JOIN messages m ON m.id=w.message
             WHERE w.name=?1 AND w.state IN ('new','waiting') ORDER BY m.id",
        )?
        .query_map([me], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut first = None;
    for (id, ts, from, to, file) in rows {
        if held.contains_key(&from) || ts + lasts(file) < now() {
            continue;
        }
        if !wanted(db, me, &from, &to)? {
            db.execute("DELETE FROM waiting WHERE message=?1 AND name=?2", params![id, me])?;
            continue;
        }
        match first {
            None => first = Some(id),
            Some(id) => return Ok(Some((message(db, id)?, true))),
        }
    }
    first.map(|id| Ok((message(db, id)?, false))).transpose()
}

fn message(db: &Connection, id: i64) -> rusqlite::Result<Msg> {
    db.query_row("SELECT id,ts,sender,recipient,text,reply_to,file_id,file_name,file_size FROM messages WHERE id=?1", [id], read)
}

/// Their computer has it. Returns who sent it.
pub fn arrived(db: &Connection, me: &str, id: i64) -> rusqlite::Result<Option<String>> {
    let told: Option<bool> = db
        .query_row("SELECT state='waiting' FROM waiting WHERE message=?1 AND name=?2 AND state<>'arrived'", params![id, me], |r| r.get(0))
        .optional()?;
    let Some(told) = told else { return Ok(None) };
    let sql = if told { "UPDATE waiting SET state='arrived' WHERE message=?1 AND name=?2" } else { "DELETE FROM waiting WHERE message=?1 AND name=?2" };
    db.execute(sql, params![id, me])?;
    db.query_row(
        "UPDATE messages SET delivered=CASE delivered WHEN '' THEN ?2 ELSE delivered||','||?2 END WHERE id=?1 RETURNING sender",
        params![id, me],
        |r| r.get(0),
    )
    .optional()
}

/// Closes the answer to a message's sender: who has it, and who it waits for now that the sender knows.
pub fn left(db: &Connection, id: i64) -> rusqlite::Result<(Vec<String>, Vec<String>)> {
    db.execute("UPDATE waiting SET state='waiting' WHERE message=?1 AND state='new'", [id])?;
    let has: Option<String> = db.query_row("SELECT delivered FROM messages WHERE id=?1", [id], |r| r.get(0)).optional()?;
    let has = has.unwrap_or_default().split(',').filter(|n| !n.is_empty()).map(str::to_string).collect();
    let waits = db.prepare("SELECT name FROM waiting WHERE message=?1 AND state='waiting' ORDER BY name")?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok((has, waits))
}

/// How many messages are waiting for this person's computer.
pub fn count(db: &Connection, me: &str) -> rusqlite::Result<i64> {
    db.query_row("SELECT COUNT(*) FROM waiting WHERE name=?1 AND state IN ('new','waiting')", [me], |r| r.get(0))
}

/// Gives up on messages that have waited too long, and forgets news nobody asked for.
pub fn expire(db: &Connection) -> rusqlite::Result<()> {
    for file in [true, false] {
        db.execute(
            "UPDATE waiting SET state='expired' WHERE state IN ('new','waiting')
                 AND message IN (SELECT id FROM messages WHERE (file_id IS NOT NULL)=?1 AND ts<?2)",
            params![file, now().saturating_sub(lasts(file))],
        )?;
    }
    db.execute("DELETE FROM waiting WHERE state IN ('arrived','expired') AND message IN (SELECT id FROM messages WHERE ts<?1)", [now().saturating_sub(2 * KEEP)])?;
    Ok(())
}

/// Nothing direct between these two is still on its way. With `rooms`, nothing at all is.
pub fn part(db: &Connection, a: &str, b: &str, rooms: bool) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM waiting WHERE (name=?1 AND message IN (SELECT id FROM messages WHERE sender=?2 AND (?3 OR recipient NOT LIKE '#%')))
             OR (name=?2 AND message IN (SELECT id FROM messages WHERE sender=?1 AND (?3 OR recipient NOT LIKE '#%')))",
        params![a, b, rooms],
    )?;
    Ok(())
}

/// Someone left a room, so what was said there no longer waits for them.
pub fn left_room(db: &Connection, room: &str, name: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM waiting WHERE name=?1 AND message IN (SELECT id FROM messages WHERE recipient=?2)", params![name, format!("#{room}")])?;
    Ok(())
}

/// Nothing to or from this person is still on its way.
pub fn forget(db: &Connection, name: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM waiting WHERE name=?1 OR message IN (SELECT id FROM messages WHERE sender=?1)", [name])?;
    Ok(())
}

/// What became of messages that waited, told once: in one room, or of direct messages.
fn news(db: &Connection, me: &str, room: Option<&str>) -> rusqlite::Result<Vec<Value>> {
    let to = room.map(|r| format!("#{r}"));
    let rows: Vec<(i64, String, bool)> = db
        .prepare(
            "SELECT w.message,w.name,w.state='arrived' FROM waiting w JOIN messages m ON m.id=w.message
             WHERE m.sender=?1 AND w.state IN ('arrived','expired')
                 AND CASE WHEN ?2 IS NULL THEN m.recipient NOT LIKE '#%' ELSE m.recipient=?2 END ORDER BY 1,2",
        )?
        .query_map(params![me, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, name, _) in &rows {
        db.execute("DELETE FROM waiting WHERE message=?1 AND name=?2", params![id, name])?;
    }
    Ok(rows.into_iter().map(|(id, name, arrived)| json!({ "id": id, "name": name, "arrived": arrived })).collect())
}

#[derive(Deserialize)]
struct Ask {
    room: Option<String>,
}

async fn tell(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Ask>) -> Result<Json<Vec<Value>>, Fail> {
    let me = user_for(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    Ok(Json(news(&db, &me, q.room.as_deref())?))
}

pub fn routes() -> Router<App> {
    Router::new().route("/api/news", post(tell))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_messages_keep_order_limits_and_manners() {
        let dir = std::env::temp_dir().join(format!("crosstalk-waiting-{}", random_hex(4)));
        let db = open_db(&dir).unwrap();
        standing::set_rules(&db, standing::Rules { everyone: false, ..Default::default() }).unwrap();
        for name in ["ann", "bob", "cat", "dan"] {
            db.execute("INSERT INTO users VALUES(?1,?1,0)", [name]).unwrap();
        }
        let befriend = |a: &str| db.execute("INSERT OR IGNORE INTO contacts(a,b) VALUES(?1,'bob'),('bob',?1)", [a]).unwrap();
        for a in ["ann", "cat", "dan"] {
            befriend(a);
        }
        let send = |from: &str, to: &str, ago: u64, file: bool| {
            db.execute(
                "INSERT INTO messages(ts,sender,recipient,text,file_id,file_name,file_size) VALUES(?1,?2,?3,'x',?4,?4,?5)",
                params![now() - ago, from, to, file.then_some("f"), file.then_some(1)],
            )
            .unwrap();
            let id = db.last_insert_rowid();
            add(&db, id, "bob").unwrap();
            left(&db, id).unwrap();
            id
        };
        let none = HashMap::new();
        let first = |held: &HashMap<String, Instant>| next(&db, "bob", held).unwrap().map(|(m, more)| (m.id, more));
        let told = |me: &str| news(&db, me, None).unwrap().iter().map(|n| (n["id"].as_i64().unwrap(), n["arrived"] == true)).collect::<Vec<_>>();

        // Oldest first, and someone held back doesn't hold up anyone else.
        let (a, b, c) = (send("ann", "bob", 9, false), send("cat", "bob", 8, false), send("ann", "bob", 7, false));
        assert_eq!(first(&none), Some((a, true)));
        assert_eq!(first(&HashMap::from([("ann".into(), Instant::now())])), Some((b, false)));
        assert_eq!(arrived(&db, "cat", a).unwrap(), None, "only bob can say that bob has it");
        assert_eq!(arrived(&db, "bob", a).unwrap().as_deref(), Some("ann"));
        assert_eq!(arrived(&db, "bob", a).unwrap(), None, "once");
        assert_eq!(first(&none), Some((b, true)));
        assert_eq!((told("ann"), told("ann"), told("cat")), (vec![(a, true)], vec![], vec![]));

        // Too old: given up on, and the sender hears. A file goes sooner than words.
        let (old, file, recent) = (send("dan", "bob", KEEP + 60, false), send("dan", "bob", FILE_TTL_SECS + 60, true), send("dan", "bob", FILE_TTL_SECS + 60, false));
        expire(&db).unwrap();
        assert_eq!(told("dan"), [(old, false), (file, false)]);
        assert_eq!(count(&db, "bob").unwrap(), 3);

        // Blocking and unfriending clear what was on its way; so does suspending someone.
        part(&db, "bob", "cat", false).unwrap();
        assert_eq!(arrived(&db, "bob", b).unwrap(), None);
        standing::set_state(&db, "dan", standing::State::Suspended).unwrap();
        standing::set_state(&db, "dan", standing::State::Ok).unwrap();
        assert_eq!(arrived(&db, "bob", recent).unwrap(), None);
        assert_eq!(first(&none), Some((c, false)));

        // Checked again on the way out, whatever changed since.
        db.execute("DELETE FROM contacts WHERE a='ann' OR b='ann'", []).unwrap();
        assert_eq!((first(&none), count(&db, "bob").unwrap()), (None, 0));
        db.execute("INSERT INTO rooms(name,owner,created) VALUES('den','ann',0)", []).unwrap();
        db.execute("INSERT INTO members(room,name) VALUES('den','bob')", []).unwrap();
        let den = send("ann", "#den", 5, false);
        assert_eq!(first(&none), Some((den, false)));
        db.execute("DELETE FROM members WHERE name='bob'", []).unwrap();
        assert_eq!(first(&none), None);
        let den = send("ann", "#den", 5, false);
        left_room(&db, "den", "bob").unwrap();
        assert_eq!(arrived(&db, "bob", den).unwrap(), None);
        // Deleting a message takes it off the list.
        befriend("ann");
        let gone = send("ann", "bob", 1, false);
        db.execute("DELETE FROM messages WHERE id=?1", [gone]).unwrap();
        assert_eq!(count(&db, "bob").unwrap(), 0);

        // Nobody can fill up someone else's.
        for _ in 0..FROM_ONE {
            send("ann", "bob", 1, false);
        }
        let to = |from: &str| split(&db, from, vec!["bob".into()]).unwrap().0.len();
        assert_eq!((to("ann"), to("cat")), (0, 1));
        for n in 0..EACH - FROM_ONE {
            send(&format!("p{}", n / 40), "bob", 1, false);
        }
        assert_eq!(to("cat"), 0);
        forget(&db, "ann").unwrap();
        assert_eq!(to("cat"), 1);
        std::fs::remove_dir_all(dir).ok();
    }
}
