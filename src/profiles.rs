// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! What people say about themselves. A username is the permanent name rooms,
//! messages and keys use; everything here can change. It is shown on the website
//! only and never sent to anyone's AI, so nobody can hide instructions in it.

use super::people::caller;
use super::*;
use serde::Serialize;

#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Debug)]
#[serde(default)]
pub struct Profile {
    /// What people see in place of the username.
    pub display: String,
    /// One line, such as what they do and where.
    pub headline: String,
    pub about: String,
    pub link: String,
    /// Such as "Europe/London", so others can see their local time.
    pub zone: String,
    /// Which of the page's colours is theirs. Without one, the page picks by username.
    pub colour: Option<u8>,
}

const COLOURS: u8 = 8;

pub fn upgrade(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS profiles(name TEXT PRIMARY KEY, body TEXT NOT NULL);")
}

pub fn forget(db: &Connection, name: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM profiles WHERE name=?1", [name])?;
    Ok(())
}

pub fn of(db: &Connection, name: &str) -> Result<Profile> {
    let body: Option<String> = db.query_row("SELECT body FROM profiles WHERE name=?1", [name], |r| r.get(0)).optional()?;
    body.map(|b| serde_json::from_str(&b).context("a profile is damaged")).unwrap_or(Ok(Profile::default()))
}

/// Only what is needed to recognise someone, for people who aren't connected to them.
pub fn brief(db: &Connection, name: &str) -> Result<Profile> {
    let p = of(db, name)?;
    Ok(Profile { display: p.display, colour: p.colour, ..Default::default() })
}

/// Text without characters that are invisible or turn the line around, which could pass one name off as another.
fn clean(what: &str, text: &str, most: usize, lines: bool) -> Result<String> {
    let text = text.trim().replace("\r\n", "\n");
    let odd = |c: char| {
        c.is_control() && !(lines && c == '\n')
            || matches!(c, '\u{ad}' | '\u{200b}' | '\u{200c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    if text.chars().any(odd) {
        bail!("your {what} has a character that can't be used here");
    }
    if text.chars().count() > most {
        bail!("your {what} can be {most} characters at most");
    }
    Ok(text)
}

fn checked(p: Profile) -> Result<Profile> {
    let link = clean("link", &p.link, 200, false)?;
    if !link.is_empty() {
        let url = reqwest::Url::parse(&link).ok().filter(|u| u.scheme() == "https" && u.username().is_empty() && u.password().is_none());
        if !url.is_some_and(|u| u.host_str().is_some_and(|h| h.contains('.'))) {
            bail!("a link starts with https://, such as https://example.com");
        }
    }
    let display = clean("name", &p.display, 40, false)?;
    if display.contains('@') {
        bail!("a name can't have an @ in it, because that marks a username");
    }
    if p.zone.len() > 40 || !p.zone.chars().all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c)) {
        bail!("that isn't a time zone");
    }
    if p.colour.is_some_and(|c| c >= COLOURS) {
        bail!("choose one of the colours");
    }
    Ok(Profile { display, headline: clean("line", &p.headline, 80, false)?, about: clean("description", &p.about, 400, true)?, link, zone: p.zone, colour: p.colour })
}

pub fn set(db: &Connection, name: &str, profile: Profile) -> Result<(), Fail> {
    let profile = checked(profile).map_err(|e| fail(StatusCode::BAD_REQUEST, e.to_string()))?;
    db.execute(
        "INSERT INTO profiles(name,body) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET body=excluded.body",
        params![name, serde_json::to_string(&profile)?],
    )?;
    Ok(())
}

async fn save(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Profile>) -> Result<Json<Value>, Fail> {
    let me = caller(&hub, &headers)?;
    if !me.website {
        return Err(fail(StatusCode::FORBIDDEN, "profiles change on the website only"));
    }
    set(&hub.db.lock().unwrap(), &me.name, q)?;
    Ok(Json(json!({})))
}

pub fn routes() -> Router<App> {
    Router::new().route("/api/me/profile", post(save))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_are_plain_text_with_safe_links() {
        let named = |display: &str| checked(Profile { display: display.into(), ..Default::default() });
        assert_eq!(named("  Zoë O’Neill 🎨 ").unwrap().display, "Zoë O’Neill 🎨");
        for bad in ["@ann", "ann\u{200b}", "\u{202e}nna", "two\nlines", &"x".repeat(41)] {
            assert!(named(bad).is_err(), "{bad:?}");
        }
        let linked = |link: &str| checked(Profile { link: link.into(), ..Default::default() }).is_ok();
        assert!(linked("") && linked("https://example.com/me"));
        for bad in ["http://example.com", "javascript:alert(1)", "https://me:pw@example.com", "https://localhost", "example.com"] {
            assert!(!linked(bad), "{bad}");
        }
        assert!(checked(Profile { about: "one\ntwo".into(), zone: "Europe/London".into(), colour: Some(7), ..Default::default() }).is_ok());
        assert!(checked(Profile { colour: Some(8), ..Default::default() }).is_err());
        assert!(checked(Profile { zone: "<b>".into(), ..Default::default() }).is_err());
    }
}
