// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Joins a server through the browser, where the person signs in or makes their account.
//!
//! The browser hands a one-time code to a listener on this computer only, and the server takes the code
//! only from whoever holds the secret behind the link. So a link sent to someone else can't connect
//! a stranger's computer to their account.

use crate::{common::*, daemon};
use anyhow::{bail, ensure, Context, Result};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::sync::mpsc;

/// How long the person has to sign in.
const LASTS: u64 = 15 * 60;
/// How long `up` waits for them. AI tools often stop a command after two minutes.
const PATIENCE: Duration = Duration::from_secs(90);

/// What the listener leaves for `up`, so running that again finds the same page.
#[derive(Serialize, Deserialize)]
struct Page {
    hub: String,
    /// A friend's sign-up code, or nothing.
    invite: String,
    link: String,
    port: u16,
    until: u64,
}

fn path() -> PathBuf {
    home().join("signin.json")
}

impl Page {
    /// The page that is waiting now, if its listener still answers.
    async fn open(hub: &str, invite: &str) -> Option<Page> {
        let page: Page = serde_json::from_slice(&std::fs::read(path()).ok()?).ok()?;
        let fits = page.hub == hub && page.invite == invite && page.until > now() + 60;
        (fits && tokio::net::TcpStream::connect(("127.0.0.1", page.port)).await.is_ok()).then_some(page)
    }
}

/// Whether people can sign in at this server from here. Asked before any settings are changed.
pub async fn check(hub: &str) -> Result<()> {
    let res = reqwest::Client::new().get(format!("{hub}/api/config")).timeout(Duration::from_secs(20)).send().await;
    let config: serde_json::Value = res.with_context(|| format!("can't reach {hub}"))?.json().await.with_context(|| format!("{hub} is not a Crosstalk server"))?;
    if config["google_client_id"].as_str().unwrap_or("").is_empty() && config["github"] != true {
        bail!("this server needs an invite. Ask an admin of it for one, then run: crosstalk up \"<invite link>\"");
    }
    ensure!(config["connect"] == true, "this server is older than this program. Sign in at {hub}/account and use the setup prompt there");
    Ok(())
}

/// Opens the sign-in page and waits a while. False if the person hasn't finished yet: the listener carries on.
pub async fn run(hub: &str, invite: &str) -> Result<bool> {
    let page = match Page::open(hub, invite).await {
        Some(page) => page,
        None => {
            let _ = std::fs::remove_file(path());
            daemon::spawn_detached(&std::env::current_exe()?, &["signin", hub, invite], "signin.log")?;
            let mut found = None;
            for _ in 0..100 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                // Someone already signed in there can be done by now.
                if Config::load().is_ok() {
                    return Ok(true);
                }
                found = Page::open(hub, invite).await;
                if found.is_some() {
                    break;
                }
            }
            found.with_context(|| format!("couldn't wait for the sign-in; see {}. Instead, sign in at {hub}/account and, under Settings, copy a prompt with an invite", home().join("signin.log").display()))?
        }
    };
    let opened = open_browser(&page.link);
    println!("{}\n{}", if opened { "Opened the sign-in page in the browser. If it isn't there, the user can open this on this computer:" } else { "The user needs to open this on this computer, to sign in or make their account:" }, page.link);
    let start = tokio::time::Instant::now();
    while start.elapsed() < PATIENCE {
        if Config::load().is_ok() {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    println!("\nWAITING FOR THE USER. Crosstalk is installed, but they haven't signed in yet.\nAsk them to finish in the browser, then run this same command again. The page works for another {} minutes.", page.until.saturating_sub(now()) / 60);
    println!("If the browser is on a different computer from this one: they sign in at {hub}/account and, under Settings, copy a prompt with an invite.");
    Ok(false)
}

fn open_browser(link: &str) -> bool {
    if std::env::var_os("CROSSTALK_NO_BROWSER").is_some() {
        return false;
    }
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("/usr/bin/open")
    } else if cfg!(windows) {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        Command::new("xdg-open")
    };
    cmd.arg(link).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // xdg-open may stay until the browser closes, so only the Mac's answer is waited for.
    match cfg!(target_os = "macos") {
        true => cmd.status().is_ok_and(|s| s.success()),
        false => cmd.spawn().is_ok(),
    }
}

struct Listener {
    hub: String,
    host: String,
    state: String,
    proof: String,
    done: mpsc::Sender<()>,
}

/// `crosstalk signin`: runs unseen until the browser comes back with a code, or time is up.
pub async fn listen(hub: &str, invite: &str) -> Result<()> {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.context("this computer doesn't let Crosstalk listen for the browser")?;
    let port = socket.local_addr()?.port();
    let (state, proof, until) = (random_hex(16), random_hex(32), now() + LASTS);
    let mut link = format!("{hub}/account#connect.{port}.{}.{state}.{until}", sha256_hex(&proof));
    if !invite.is_empty() {
        link += &format!(".{invite}");
    }
    write_private(&path(), &serde_json::to_vec(&Page { hub: hub.into(), invite: invite.into(), link: link.clone(), port, until })?)?;
    let (done, mut finished) = mpsc::channel(1);
    let listener = std::sync::Arc::new(Listener { hub: hub.into(), host: format!("127.0.0.1:{port}"), state, proof, done });
    let app = axum::Router::new().route("/", axum::routing::get(back)).with_state(listener);
    tokio::select! {
        served = axum::serve(socket, app) => served?,
        _ = tokio::time::timeout(Duration::from_secs(LASTS), finished.recv()) => {
            // The browser still has to read where to go next.
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    // Another page may have taken over since.
    if std::fs::read(path()).ok().and_then(|raw| serde_json::from_slice::<Page>(&raw).ok()).is_some_and(|p| p.link == link) {
        let _ = std::fs::remove_file(path());
    }
    Ok(())
}

#[derive(Deserialize)]
struct Back {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

async fn back(State(l): State<std::sync::Arc<Listener>>, headers: HeaderMap, Query(q): Query<Back>) -> Response {
    let plain = |code: StatusCode, text: String| (code, [(header::CONNECTION, "close")], text).into_response();
    // Only the page this program opened knows the state. Another website could still send a browser here.
    if headers.get(header::HOST).is_none_or(|h| h != l.host.as_str()) || q.state != l.state {
        return plain(StatusCode::FORBIDDEN, "This didn't come from the Crosstalk sign-in page.".into());
    }
    match crate::join_with(&l.hub, &q.code, &l.proof).await {
        Ok(_) => {
            let _ = l.done.try_send(());
            ([(header::CONNECTION, "close")], Redirect::to(&format!("{}/account#connected", l.hub))).into_response()
        }
        Err(e) => plain(StatusCode::BAD_GATEWAY, format!("Crosstalk couldn't connect this computer: {e:#}.\nGo back to your AI and ask it to run the setup again.")),
    }
}
