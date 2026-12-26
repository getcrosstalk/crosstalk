// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Friend requests, removing friends, and what each friend's direct messages
//! may lead to. Friends are the `contacts` table; people who only share a room
//! can also reach each other, but are not friends.

use super::people::{befriend, caller, hidden};
use super::*;
use serde::Serialize;

const DAY: u64 = 86_400;
const REQUESTS_PER_DAY: i64 = 20;
/// How long a declined request, or a removal, keeps the same person from asking again.
const QUIET: u64 = 30 * DAY;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Asking {
    /// Anyone who types this person's exact name.
    #[default]
    Anyone,
    /// Only people in one of their rooms, with a friend in common, or who work on the same repository when both
    /// have looked for that.
    Known,
    Nobody,
}

impl Asking {
    pub fn as_str(self) -> &'static str {
        match self {
            Asking::Anyone => "anyone",
            Asking::Known => "known",
            Asking::Nobody => "nobody",
        }
    }
}

/// `state` is "sent", "declined" (the asker still sees it as sent), "dropped" (declined, then
/// cancelled by the asker), "cancelled" (by the asker, unanswered) or "removed" (they were friends
/// until `whom` ended it). Cancelled ones stay, so they still count towards the day's limit.
pub const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS requests(who TEXT NOT NULL, whom TEXT NOT NULL, ts INTEGER NOT NULL,
        state TEXT NOT NULL DEFAULT 'sent', PRIMARY KEY(who,whom));
    CREATE TABLE IF NOT EXISTS friend_levels(who TEXT NOT NULL, whom TEXT NOT NULL, level TEXT NOT NULL, PRIMARY KEY(who,whom));";

pub fn upgrade(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)?;
    if db.prepare("SELECT requests FROM settings").is_err() {
        db.execute_batch(
            "BEGIN;
             ALTER TABLE settings ADD COLUMN requests TEXT NOT NULL DEFAULT 'anyone';
             ALTER TABLE settings ADD COLUMN vet INTEGER NOT NULL DEFAULT 0;
             COMMIT;",
        )?;
    }
    // Which AI answers in the background is '' for the first one that is connected.
    if db.prepare("SELECT background FROM settings").is_err() {
        db.execute_batch(
            "BEGIN;
             ALTER TABLE settings ADD COLUMN background INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE settings ADD COLUMN answerer TEXT NOT NULL DEFAULT '';
             ALTER TABLE settings ADD COLUMN per_hour INTEGER NOT NULL DEFAULT 20;
             COMMIT;",
        )?;
    }
    Ok(())
}

pub fn forget(db: &Connection, name: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM requests WHERE who=?1 OR whom=?1", [name])?;
    db.execute("DELETE FROM friend_levels WHERE who=?1 OR whom=?1", [name])?;
    Ok(())
}

/// Clears whatever was asked between two people, because it no longer matters.
pub fn settle(db: &Connection, a: &str, b: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM requests WHERE (who=?1 AND whom=?2) OR (who=?2 AND whom=?1)", [a, b])?;
    Ok(())
}

/// Who asked `me`, with when. Not anyone who has since been suspended or not yet approved.
pub fn asked(db: &Connection, me: &str) -> rusqlite::Result<Vec<Value>> {
    db.prepare(
        "SELECT who,ts FROM requests WHERE whom=?1 AND state='sent'
             AND who NOT IN (SELECT name FROM standing WHERE state<>'ok') ORDER BY ts",
    )?
    .query_map([me], |r| Ok(json!({ "name": r.get::<_, String>(0)?, "ts": r.get::<_, i64>(1)? })))?
    .collect()
}

/// Who `me` has asked. A declined request looks the same as one nobody has answered.
pub fn asking(db: &Connection, me: &str) -> rusqlite::Result<Vec<Value>> {
    db.prepare("SELECT whom,ts FROM requests WHERE who=?1 AND state IN ('sent','declined') ORDER BY ts")?
        .query_map([me], |r| Ok(json!({ "name": r.get::<_, String>(0)?, "ts": r.get::<_, i64>(1)? })))?
        .collect()
}

/// What direct messages may lead to, by sender. Friends get `me`'s choice, or no limit beyond
/// their computer's. Anyone missing can only chat.
pub fn levels(db: &Connection, me: &str) -> Result<HashMap<String, Safeguard>> {
    let chosen: HashMap<String, String> = db
        .prepare("SELECT whom,level FROM friend_levels WHERE who=?1")?
        .query_map([me], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(people::friends(db, me)?
        .into_iter()
        .map(|n| {
            let level = chosen.get(&n).map(|l| l.parse().unwrap_or_default()).unwrap_or(Safeguard::Full);
            (n, level)
        })
        .collect())
}

fn state(db: &Connection, who: &str, whom: &str) -> rusqlite::Result<Option<(String, u64)>> {
    db.query_row("SELECT state,ts FROM requests WHERE who=?1 AND whom=?2", [who, whom], |r| Ok((r.get(0)?, r.get(1)?))).optional()
}

/// Whether `whom` has turned `who` away recently, by declining or by ending the friendship.
pub fn turned_away(db: &Connection, who: &str, whom: &str) -> rusqlite::Result<bool> {
    Ok(state(db, who, whom)?.is_some_and(|(s, ts)| s != "sent" && s != "cancelled" && ts + QUIET > now()))
}

/// Leaves a request for `whom` to answer. Someone they turned away recently gets no sign of that.
pub fn knock(db: &Connection, who: &str, whom: &str) -> Result<(), Fail> {
    match state(db, who, whom)? {
        // Asking and cancelling over and over would pester them. Declined or not, the answer is the same.
        Some((s, ts)) if (s == "cancelled" || s == "dropped") && ts + DAY > now() => {
            return Err(fail(StatusCode::TOO_MANY_REQUESTS, format!("you cancelled a request to {whom} in the last day; try again tomorrow")));
        }
        Some((s, _)) if s == "sent" => {}
        Some((s, _)) if s != "removed" && turned_away(db, who, whom)? => {
            db.execute("UPDATE requests SET state='declined' WHERE who=?1 AND whom=?2", [who, whom])?;
        }
        // A former friend may ask once. If that is declined, they are turned away like anyone else.
        _ => {
            db.execute("INSERT OR REPLACE INTO requests(who,whom,ts,state) VALUES(?1,?2,?3,'sent')", params![who, whom, now()])?;
        }
    }
    Ok(())
}

fn withdraw(db: &Connection, who: &str, whom: &str) -> rusqlite::Result<usize> {
    db.execute(
        "UPDATE requests SET state=CASE state WHEN 'sent' THEN 'cancelled' ELSE 'dropped' END, ts=?3
             WHERE who=?1 AND whom=?2 AND state IN ('sent','declined')",
        params![who, whom, now()],
    )
}

/// Whether `whom` takes requests from `who`.
pub fn takes_requests(db: &Connection, whom: &str, who: &str) -> Result<bool> {
    let known: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE name=?1 UNION SELECT 1 FROM accounts WHERE name=?1)",
        [whom],
        |r| r.get(0),
    )?;
    if !known || standing::of(db, whom)?.1 != standing::State::Ok || hidden(db, who)?.contains(whom) {
        return Ok(false);
    }
    Ok(match people::preferences(db, whom)?.requests {
        Asking::Anyone => true,
        Asking::Nobody => false,
        Asking::Known => db.query_row(
            "SELECT EXISTS(SELECT 1 FROM members a JOIN members b ON a.room=b.room WHERE a.name=?1 AND b.name=?2
                 UNION SELECT 1 FROM contacts a JOIN contacts b ON a.b=b.b WHERE a.a=?1 AND b.a=?2)",
            [whom, who],
            |r| r.get(0),
        )? || github::work_together(db, whom, who)?,
    })
}

#[derive(Debug, PartialEq)]
enum Asked {
    Sent,
    /// They had already asked, so asking back settles it.
    Friends,
}

fn ask(db: &Connection, me: &str, name: &str) -> Result<Asked, Fail> {
    if name == me {
        return Err(fail(StatusCode::BAD_REQUEST, "that's you"));
    }
    if people::blocked_by(db, me)?.iter().any(|n| n == name) {
        return Err(fail(StatusCode::CONFLICT, format!("you have blocked {name}; unblock them first")));
    }
    let hidden = hidden(db, me)?;
    if !hidden.contains(name) && (people::are_friends(db, me, name)? || people::friends(db, me)?.iter().any(|n| n == name)) {
        return Err(fail(StatusCode::CONFLICT, format!("{name} is already your friend")));
    }
    let theirs = state(db, name, me)?.is_some_and(|(s, _)| s == "sent" || s == "declined");
    if theirs && standing::of(db, name)?.1 == standing::State::Ok && !hidden.contains(name) {
        befriend(db, me, name)?;
        return Ok(Asked::Friends);
    }
    // One answer for every reason, so this can't be used to find out who has blocked whom.
    if !valid_name(name) || !takes_requests(db, name, me)? {
        return Err(fail(StatusCode::NOT_FOUND, "nobody by that name takes friend requests. Check the name, or send them your invite link"));
    }
    let today: i64 = db.query_row("SELECT COUNT(*) FROM requests WHERE who=?1 AND ts>=?2", params![me, now() - DAY], |r| r.get(0))?;
    if today >= REQUESTS_PER_DAY {
        return Err(fail(StatusCode::TOO_MANY_REQUESTS, "that's a lot of requests for one day; try again tomorrow"));
    }
    knock(db, me, name)?;
    Ok(Asked::Sent)
}

#[derive(Deserialize)]
struct Person {
    name: String,
}

type Reply = Result<Json<Value>, Fail>;

/// The same lists for the website, the command line and the person's AI.
async fn list(State(hub): State<App>, headers: HeaderMap) -> Reply {
    let me = match headers.contains_key(header::AUTHORIZATION) {
        true => user_for(&hub, &headers)?,
        false => accounts::signed_in(&hub, &headers)?.name,
    };
    let db = hub.db.lock().unwrap();
    Ok(Json(json!({ "friends": people::friends(&db, &me)?, "requests": asked(&db, &me)?, "sent": asking(&db, &me)?,
        "blocked": people::blocked_by(&db, &me)? })))
}

async fn request(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Reply {
    let me = caller(&hub, &headers)?.name;
    let db = hub.db.lock().unwrap();
    let done = ask(&db, &me, &q.name)?;
    rooms::push(&hub, &db, &[me, q.name])?;
    Ok(Json(json!({ "friends": done == Asked::Friends })))
}

async fn accept(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Reply {
    let me = caller(&hub, &headers)?.name;
    let db = hub.db.lock().unwrap();
    if !asked(&db, &me)?.iter().any(|r| r["name"] == q.name.as_str()) {
        return Err(fail(StatusCode::NOT_FOUND, format!("there's no friend request from {:?}", q.name)));
    }
    befriend(&db, &me, &q.name)?;
    rooms::push(&hub, &db, &[me, q.name])?;
    Ok(Json(json!({})))
}

async fn decline(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Reply {
    let me = caller(&hub, &headers)?.name;
    let db = hub.db.lock().unwrap();
    db.execute("UPDATE requests SET state='declined', ts=?3 WHERE who=?1 AND whom=?2 AND state='sent'", params![q.name, me, now()])?;
    rooms::push(&hub, &db, &[me])?;
    Ok(Json(json!({})))
}

async fn cancel(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Reply {
    let me = caller(&hub, &headers)?.name;
    let db = hub.db.lock().unwrap();
    withdraw(&db, &me, &q.name)?;
    rooms::push(&hub, &db, &[q.name])?;
    Ok(Json(json!({})))
}

/// Ends a friendship both ways. They still share any rooms.
async fn remove(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Person>) -> Reply {
    let me = caller(&hub, &headers)?.name;
    let mut db = hub.db.lock().unwrap();
    let tx = db.transaction()?;
    if standing::rules(&tx)?.everyone {
        return Err(fail(StatusCode::BAD_REQUEST, "on this server everyone is connected; you can block someone instead"));
    }
    if tx.execute("DELETE FROM contacts WHERE (a=?1 AND b=?2) OR (a=?2 AND b=?1)", [&me, &q.name])? == 0 {
        return Err(fail(StatusCode::NOT_FOUND, "you have no friend by that name"));
    }
    settle(&tx, &me, &q.name)?;
    tx.execute("DELETE FROM friend_levels WHERE (who=?1 AND whom=?2) OR (who=?2 AND whom=?1)", [&me, &q.name])?;
    waiting::part(&tx, &me, &q.name, false)?;
    // Their old copy of this person's link must not make them friends again by itself.
    tx.execute("INSERT INTO requests(who,whom,ts,state) VALUES(?1,?2,?3,'removed')", params![q.name, me, now()])?;
    tx.commit()?;
    rooms::push(&hub, &db, &[me, q.name])?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Choice {
    name: String,
    level: Safeguard,
}

/// From the website only, so an AI can't loosen its own limits.
async fn level(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Choice>) -> Reply {
    let me = caller(&hub, &headers)?;
    if !me.website {
        return Err(fail(StatusCode::FORBIDDEN, "permission levels change on the website only"));
    }
    let db = hub.db.lock().unwrap();
    if !people::friends(&db, &me.name)?.contains(&q.name) {
        return Err(fail(StatusCode::NOT_FOUND, "you have no friend by that name"));
    }
    db.execute(
        "INSERT INTO friend_levels(who,whom,level) VALUES(?1,?2,?3) ON CONFLICT(who,whom) DO UPDATE SET level=excluded.level",
        params![me.name, q.name, q.level.as_str()],
    )?;
    rooms::push(&hub, &db, &[me.name])?;
    Ok(Json(json!({})))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/friends", get(list))
        .route("/api/friends/request", post(request))
        .route("/api/friends/accept", post(accept))
        .route("/api/friends/decline", post(decline))
        .route("/api/friends/cancel", post(cancel))
        .route("/api/friends/remove", post(remove))
        .route("/api/friends/level", post(level))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asking_declining_and_who_may_ask() {
        let dir = std::env::temp_dir().join(format!("crosstalk-friends-{}", random_hex(4)));
        let db = open_db(&dir).unwrap();
        for name in ["ann", "bob", "cat", "dan"] {
            accounts::create(&db, name, "x@x.com", name).unwrap();
            db.execute("INSERT INTO users VALUES(?1,?1,0)", [name]).unwrap();
        }
        let go = |me: &str, name: &str| ask(&db, me, name).map_err(|e| e.0.as_u16());
        let names = |v: Vec<Value>| v.iter().map(|x| x["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let decline = |who: &str, me: &str| db.execute("UPDATE requests SET state='declined', ts=?3 WHERE who=?1 AND whom=?2", params![who, me, now()]).unwrap();

        assert_eq!(go("ann", "ann"), Err(400));
        assert_eq!(go("ann", "nobody"), Err(404));
        assert_eq!(go("ann", "bob"), Ok(Asked::Sent));
        assert_eq!(names(asked(&db, "bob").unwrap()), ["ann"]);

        // Declined: ann can't tell, and asking again reaches nobody.
        decline("ann", "bob");
        assert_eq!(names(asking(&db, "ann").unwrap()), ["bob"]);
        assert_eq!(go("ann", "bob"), Ok(Asked::Sent));
        assert!(asked(&db, "bob").unwrap().is_empty());
        db.execute("UPDATE requests SET ts=?1", [now() - QUIET - 1]).unwrap();
        assert_eq!(go("ann", "bob"), Ok(Asked::Sent));
        assert_eq!(names(asked(&db, "bob").unwrap()), ["ann"], "after a month they may ask again");
        // Bob asking back is a yes.
        assert_eq!(go("bob", "ann"), Ok(Asked::Friends));
        assert_eq!(go("ann", "bob"), Err(409));
        assert!(asking(&db, "ann").unwrap().is_empty());

        // Cancelled: gone for both, and asking again straight away is refused, declined or not.
        for declined in [false, true] {
            db.execute("DELETE FROM requests", []).unwrap();
            assert_eq!(go("dan", "bob"), Ok(Asked::Sent));
            if declined {
                decline("dan", "bob");
            }
            withdraw(&db, "dan", "bob").unwrap();
            assert!(asking(&db, "dan").unwrap().is_empty() && asked(&db, "bob").unwrap().is_empty());
            assert_eq!(go("dan", "bob"), Err(429));
            db.execute("UPDATE requests SET ts=?1", [now() - DAY - 1]).unwrap();
            assert_eq!(go("dan", "bob"), Ok(Asked::Sent));
            assert_eq!(asked(&db, "bob").unwrap().len(), usize::from(!declined));
        }
        db.execute("DELETE FROM requests", []).unwrap();

        // Who may ask.
        let prefer = |name: &str, v: Asking| {
            db.execute("INSERT INTO settings(name,answers,requests) VALUES(?1,1,?2) ON CONFLICT(name) DO UPDATE SET requests=excluded.requests", [name, v.as_str()]).unwrap()
        };
        prefer("ann", Asking::Known);
        assert_eq!(go("cat", "ann"), Err(404));
        befriend(&db, "cat", "bob").unwrap();
        assert_eq!(go("cat", "ann"), Ok(Asked::Sent), "bob is a friend of both");
        prefer("dan", Asking::Nobody);
        assert_eq!(go("cat", "dan"), Err(404));
        prefer("dan", Asking::Anyone);
        db.execute("INSERT INTO blocks VALUES('dan','cat')", []).unwrap();
        assert_eq!(go("cat", "dan"), Err(404), "a block looks like nobody is there");
        standing::set_state(&db, "dan", standing::State::Suspended).unwrap();
        assert_eq!(go("ann", "dan"), Err(404));

        // Levels: a friend's choice, everything else chat by absence.
        db.execute("INSERT INTO friend_levels VALUES('bob','ann','read')", []).unwrap();
        let l = levels(&db, "bob").unwrap();
        assert_eq!((l.get("ann"), l.get("cat"), l.get("dan")), (Some(&Safeguard::Read), Some(&Safeguard::Full), None));
        drop(db);
        std::fs::remove_dir_all(dir).ok();
    }
}
