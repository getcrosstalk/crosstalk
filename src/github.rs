// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! "Continue with GitHub", and finding people who work on the same repositories.
//!
//! The browser goes to GitHub and comes back with a code, which this server swaps for a token. The
//! token is used once, for the few things below, and then revoked. It is never stored.

use super::*;
use super::standing::State as Standing;
use axum::response::Redirect;

const COOKIE: &str = "ct_github";
/// How long someone has to come back from GitHub, and then to choose a name.
const MINUTES: u64 = 10;
/// People on their way to GitHub at once.
const MOST: usize = 5000;
const MOST_REPOS: usize = 2000;
/// How long shared repositories count before the person has to look again, as people change teams.
const KEEP: u64 = 90 * 86_400;

pub const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS logins(sub TEXT PRIMARY KEY, login TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS repos(name TEXT NOT NULL, repo TEXT NOT NULL, ts INTEGER NOT NULL, PRIMARY KEY(name,repo));
    CREATE INDEX IF NOT EXISTS repos_by_repo ON repos(repo);
    CREATE TABLE IF NOT EXISTS looking(name TEXT PRIMARY KEY, ts INTEGER NOT NULL, key TEXT NOT NULL);";

enum Step {
    /// At GitHub. `who` is set for someone signed in who is looking for people they work with.
    Away { verifier: String, who: Option<String> },
    /// Back, and known by their account there.
    Back { sub: String, login: String, first_name: String },
}

#[derive(Default)]
pub struct GitHub {
    client_id: String,
    secret: String,
    /// The app's name in its address. Without it people can sign in, but not look for others.
    app: String,
    site: String,
    api: String,
    steps: Mutex<HashMap<String, (Instant, Step)>>,
}

impl GitHub {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).unwrap_or_default().trim().trim_end_matches('/').to_string();
        let own = var("CROSSTALK_GITHUB_URL");
        let (site, api) = match own.as_str() {
            "" => ("https://github.com".into(), "https://api.github.com".into()),
            // Where GitHub Enterprise Server keeps its API.
            _ => (own.clone(), format!("{own}/api/v3")),
        };
        GitHub { client_id: var("CROSSTALK_GITHUB_CLIENT_ID"), secret: var("CROSSTALK_GITHUB_CLIENT_SECRET"), app: var("CROSSTALK_GITHUB_APP"), site, api, steps: Default::default() }
    }

    pub fn on(&self) -> bool {
        !self.client_id.is_empty() && !self.secret.is_empty()
    }

    pub fn finds(&self) -> bool {
        self.on() && !self.app.is_empty()
    }

    fn put(&self, key: &str, step: Step) -> Result<(), Fail> {
        let mut steps = self.steps.lock().unwrap();
        steps.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(MINUTES * 60));
        if steps.len() >= MOST {
            return Err(fail(StatusCode::TOO_MANY_REQUESTS, "many people are signing in at the moment; try again in a few minutes"));
        }
        steps.insert(key.into(), (Instant::now(), step));
        Ok(())
    }

    fn take(&self, key: &str) -> Option<Step> {
        self.steps.lock().unwrap().remove(key).filter(|(at, _)| at.elapsed() < Duration::from_secs(MINUTES * 60)).map(|(_, s)| s)
    }

    /// What is kept of a repository: enough to see that two people have the same one, and nothing to say which.
    /// The secret isn't in the database, so a copy of that alone doesn't give the repositories away.
    fn mark(&self, repo: u64) -> String {
        sha256_hex(&format!("repo {repo} {}", self.secret))
    }

    /// Changes with the secret, as marks made with another one match nothing.
    fn key(&self) -> String {
        sha256_hex(&format!("key {}", self.secret))
    }
}

fn base64url(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    data.chunks(3)
        .flat_map(|c| {
            let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
            (0..=c.len()).map(move |i| char::from(ABC[(n >> (18 - 6 * i) & 63) as usize]))
        })
        .collect()
}

fn challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    base64url(&Sha256::digest(verifier))
}

fn cookie(value: &str, age: u64) -> (header::HeaderName, String) {
    (header::SET_COOKIE, format!("{COOKIE}={value}; Path=/api/auth/github; Max-Age={age}; HttpOnly; Secure; SameSite=Lax"))
}

#[derive(Deserialize)]
struct Start {
    /// Look for people who share repositories, rather than sign in.
    #[serde(default)]
    find: bool,
}

/// Gives the page GitHub's address to go to. The cookie ties the answer to this browser, so nobody can be
/// signed in to somebody else's account by opening a link.
async fn start(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Start>) -> Result<Response, Fail> {
    let gh = &hub.github;
    if hub.google.public_url.is_empty() || !(if q.find { gh.finds() } else { gh.on() }) {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "GitHub isn't set up on this server"));
    }
    let who = match q.find {
        true => Some(accounts::signed_in(&hub, &headers)?.name),
        false => None,
    };
    if let Some(name) = &who {
        check_rate(&hub, &format!("{name} changes"))?;
    }
    let (key, verifier) = (random_hex(32), random_hex(32));
    let back = format!("{}/api/auth/github/callback", hub.google.public_url);
    let url = reqwest::Url::parse_with_params(
        &format!("{}/login/oauth/authorize", gh.site),
        [("client_id", gh.client_id.as_str()), ("redirect_uri", &back), ("state", &key), ("code_challenge", &challenge(&verifier)), ("code_challenge_method", "S256")],
    )?;
    gh.put(&key, Step::Away { verifier, who })?;
    Ok(([cookie(&key, MINUTES * 60)], Json(json!({ "url": url.as_str() }))).into_response())
}

#[derive(Deserialize)]
struct Answer {
    code: Option<String>,
    state: Option<String>,
}

/// GitHub sends the browser back here. The page says how it went, from the word after `github=`.
async fn callback(State(hub): State<App>, headers: HeaderMap, Query(q): Query<Answer>) -> Response {
    let to = |word: &str| Redirect::to(&format!("/account?github={word}")).into_response();
    let key = accounts::cookie_named(&headers, COOKIE).unwrap_or("").to_string();
    let step = match q.state {
        Some(state) if !key.is_empty() && state == key => hub.github.take(&key),
        _ => None,
    };
    let Some(Step::Away { verifier, who }) = step else { return to("again") };
    let Some(code) = q.code else { return to("no") };
    match arrived(&hub, &headers, &key, &code, &verifier, who).await {
        Ok(word) => to(word),
        Err(e) => {
            // Never the code or a token, which these errors don't hold.
            eprintln!("GitHub sign-in failed: {e:#}");
            to("failed")
        }
    }
}

async fn arrived(hub: &App, headers: &HeaderMap, key: &str, code: &str, verifier: &str, who: Option<String>) -> Result<&'static str> {
    let gh = &hub.github;
    let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).user_agent("crosstalk").build()?;
    let back = format!("{}/api/auth/github/callback", hub.google.public_url);
    let form = [("client_id", gh.client_id.as_str()), ("client_secret", &gh.secret), ("code", code), ("redirect_uri", &back), ("code_verifier", verifier)];
    // Without the address in errors, in case one ever holds something private.
    let got = http.post(format!("{}/login/oauth/access_token", gh.site)).header("accept", "application/json").form(&form).send().await.map_err(|e| e.without_url())?;
    let got: Value = got.json().await.map_err(|e| e.without_url())?;
    let token = got["access_token"].as_str().with_context(|| format!("GitHub gave no token ({})", got["error"].as_str().unwrap_or("no reason")))?;
    let done = use_token(hub, headers, &http, token, key, who).await;
    let revoke = http.delete(format!("{}/applications/{}/token", gh.api, gh.client_id)).basic_auth(&gh.client_id, Some(&gh.secret)).json(&json!({ "access_token": token }));
    match revoke.send().await {
        Ok(r) if r.status().is_success() => {}
        // It runs out by itself.
        Ok(r) => eprintln!("GitHub didn't revoke a token: {}", r.status()),
        Err(e) => eprintln!("GitHub didn't revoke a token: {}", e.without_url()),
    }
    done
}

async fn use_token(hub: &App, headers: &HeaderMap, http: &reqwest::Client, token: &str, key: &str, who: Option<String>) -> Result<&'static str> {
    let gh = &hub.github;
    let ask = |path: String| async move {
        let r = http.get(format!("{}{path}", gh.api)).bearer_auth(token).header("accept", "application/vnd.github+json").send().await.map_err(|e| e.without_url())?;
        anyhow::Ok(r.error_for_status().map_err(|e| e.without_url())?.json::<Value>().await.map_err(|e| e.without_url())?)
    };
    let Some(name) = who else {
        let user = ask("/user".into()).await?;
        let id = user["id"].as_u64().context("GitHub gave no account number")?;
        let login: String = user["login"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c)).take(60).collect();
        let first_name = user["name"].as_str().and_then(|n| n.split_whitespace().next()).unwrap_or(&login).chars().take(40).collect();
        gh.put(key, Step::Back { sub: format!("github:{id}"), login, first_name }).map_err(|e| anyhow::anyhow!(e.1))?;
        return Ok("back");
    };
    // They may have signed out, or in as somebody else, on the way.
    if !accounts::signed_in(hub, headers).is_ok_and(|me| me.name == name) {
        return Ok("again");
    }
    let mut marks = std::collections::HashSet::new();
    let installed = ask("/user/installations?per_page=100".into()).await?;
    'all: for id in installed["installations"].as_array().into_iter().flatten().filter_map(|i| i["id"].as_u64()) {
        for page in 1.. {
            let list = ask(format!("/user/installations/{id}/repositories?per_page=100&page={page}")).await?;
            let list = list["repositories"].as_array().cloned().unwrap_or_default();
            marks.extend(list.iter().filter(|r| works_on(r)).filter_map(|r| r["id"].as_u64()).map(|id| gh.mark(id)));
            if marks.len() >= MOST_REPOS {
                break 'all;
            }
            if list.len() < 100 || page >= 20 {
                break;
            }
        }
    }
    let mut db = hub.db.lock().unwrap();
    let tx = db.transaction()?;
    keep(&tx, &name, &marks, &gh.key())?;
    tx.commit()?;
    Ok(if marks.is_empty() { "none" } else { "found" })
}

/// Anyone can read a public repository, so being able to says nothing about who works on it.
fn works_on(repo: &Value) -> bool {
    repo["private"] == true || repo["permissions"]["push"] == true
}

fn keep(db: &Connection, name: &str, marks: &std::collections::HashSet<String>, key: &str) -> rusqlite::Result<()> {
    stop(db, name)?;
    for mark in marks {
        db.execute("INSERT INTO repos VALUES(?1,?2,?3)", params![name, mark, now()])?;
    }
    db.execute("INSERT INTO looking VALUES(?1,?2,?3)", params![name, now(), key])?;
    Ok(())
}

fn stop(db: &Connection, name: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM repos WHERE name=?1", [name])?;
    db.execute("DELETE FROM looking WHERE name=?1", [name])?;
    Ok(())
}

pub fn forget(db: &Connection, name: &str) -> rusqlite::Result<()> {
    stop(db, name)
}

/// Drops what is too old, or was made with another secret.
pub fn expire(db: &Connection, gh: &GitHub) -> rusqlite::Result<()> {
    db.execute("DELETE FROM looking WHERE ts<?1 OR key<>?2", params![now() - KEEP, gh.key()])?;
    db.execute("DELETE FROM repos WHERE name NOT IN (SELECT name FROM looking)", [])?;
    Ok(())
}

/// Whether both have looked and work on something together.
pub fn work_together(db: &Connection, a: &str, b: &str) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM repos x JOIN repos y ON x.repo=y.repo WHERE x.name=?1 AND y.name=?2)", [a, b], |r| r.get(0))
}

/// How many repositories this person's search found. None if they haven't looked.
pub fn count(db: &Connection, name: &str) -> rusqlite::Result<Option<i64>> {
    db.query_row("SELECT (SELECT COUNT(*) FROM repos WHERE name=?1) FROM looking WHERE name=?1", [name], |r| r.get(0)).optional()
}

/// People who looked as well, share a repository and could be asked: with how many they share.
fn found(db: &Connection, me: &str) -> Result<Vec<Value>> {
    let all: Vec<(String, i64)> = db
        .prepare("SELECT y.name,COUNT(*) FROM repos x JOIN repos y ON x.repo=y.repo AND y.name<>x.name WHERE x.name=?1 GROUP BY y.name ORDER BY 2 DESC,1 LIMIT 200")?
        .query_map([me], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let asked: Vec<Value> = friends::asked(db, me)?.into_iter().chain(friends::asking(db, me)?).collect();
    let mut out = Vec::new();
    for (name, shared) in all {
        let known = people::are_friends(db, me, &name)? || asked.iter().any(|p| p["name"] == name.as_str());
        if !known && standing::of(db, &name)?.1 == Standing::Ok && friends::takes_requests(db, &name, me)? {
            out.push(json!({ "name": name, "shared": shared }));
        }
    }
    out.truncate(50);
    Ok(out)
}

/// For the friends page. Null where the server can't look.
pub fn panel(gh: &GitHub, db: &Connection, me: &str) -> Result<Value> {
    if !gh.finds() {
        return Ok(Value::Null);
    }
    let count = count(db, me)?;
    let people = if count.is_some() { found(db, me)? } else { vec![] };
    Ok(json!({ "repositories": count, "people": people, "install": format!("{}/apps/{}/installations/new", gh.site, gh.app) }))
}

#[derive(Deserialize)]
struct Finish {
    invite: Option<String>,
    name: Option<String>,
    display: Option<String>,
}

/// The second half of signing in, from the page. Someone new is asked for a name first and sends this again.
async fn finish(State(hub): State<App>, headers: HeaderMap, Json(q): Json<Finish>) -> Result<Response, Fail> {
    let late = || fail(StatusCode::UNAUTHORIZED, "that took too long. Press Continue with GitHub again");
    let key = accounts::cookie_named(&headers, COOKIE).ok_or_else(late)?;
    let Some(Step::Back { sub, login, first_name }) = hub.github.take(key) else { return Err(late()) };
    // Their email address isn't asked for, so nothing here can be matched by one.
    let who = people::Newcomer { sub: &sub, email: "", first_name: &first_name };
    let entered = accounts::enter(&hub, &who, q.invite.as_deref(), q.name.as_deref(), q.display.as_deref());
    if let Ok(accounts::Entered::In(_)) = &entered {
        hub.db.lock().unwrap().execute("INSERT OR REPLACE INTO logins VALUES(?1,?2)", [&sub, &login])?;
    } else {
        // For another go, with a name or a link.
        hub.github.put(key, Step::Back { sub, login, first_name })?;
    }
    Ok(entered?.into_response())
}

async fn turn_off(State(hub): State<App>, headers: HeaderMap, Json(_): Json<Value>) -> Result<Json<Value>, Fail> {
    let me = accounts::signed_in(&hub, &headers)?;
    let db = hub.db.lock().unwrap();
    stop(&db, &me.name)?;
    Ok(Json(json!({})))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/auth/github", post(start))
        .route("/api/auth/github/callback", get(callback))
        .route("/api/auth/github/finish", post(finish))
        .route("/api/me/github/off", post(turn_off))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_challenge_is_the_one_in_the_standard() {
        // From RFC 7636, appendix B.
        assert_eq!(challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn only_people_who_looked_and_can_be_asked_are_found() {
        let dir = std::env::temp_dir().join(format!("crosstalk-github-{}", random_hex(4)));
        let db = open_db(&dir).unwrap();
        for name in ["ann", "bob", "cat", "dan", "eve", "fay"] {
            accounts::create(&db, name, "", name).unwrap();
        }
        let gh = GitHub { client_id: "i".into(), secret: "s".into(), app: "a".into(), ..Default::default() };
        let look = |name: &str, repos: &[u64]| keep(&db, name, &repos.iter().map(|r| gh.mark(*r)).collect(), &gh.key()).unwrap();
        let names = |me: &str| panel(&gh, &db, me).unwrap()["people"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        look("ann", &[1, 2, 3]);
        look("bob", &[2, 3]);
        look("cat", &[3]);
        look("dan", &[9]);
        look("eve", &[1]);
        assert_eq!(names("ann"), ["bob", "cat", "eve"]);
        assert_eq!(panel(&gh, &db, "fay").unwrap()["repositories"], Value::Null, "she hasn't looked, and nobody sees her");
        assert!(names("dan").is_empty());

        people::befriend(&db, "ann", "bob").unwrap();
        db.execute("INSERT INTO blocks VALUES('cat','ann')", []).unwrap();
        standing::set_state(&db, "eve", Standing::Suspended).unwrap();
        assert!(names("ann").is_empty());
        look("ann", &[]);
        assert_eq!(count(&db, "ann").unwrap(), Some(0));
        assert!(!work_together(&db, "ann", "bob").unwrap() && work_together(&db, "bob", "cat").unwrap());

        // A new secret makes every mark useless, and old ones are dropped.
        expire(&db, &gh).unwrap();
        assert_eq!(count(&db, "bob").unwrap(), Some(2));
        expire(&db, &GitHub { secret: "t".into(), ..Default::default() }).unwrap();
        assert_eq!((count(&db, "bob").unwrap(), work_together(&db, "bob", "cat").unwrap()), (None, false));
        assert!(works_on(&json!({ "private": true })) && works_on(&json!({ "permissions": { "push": true } })) && !works_on(&json!({ "private": false, "permissions": { "pull": true } })));
        drop(db);
        std::fs::remove_dir_all(dir).ok();
    }
}
