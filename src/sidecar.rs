// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Runs inside the Antigravity app, which lets only programs it started itself speak to a conversation.
//! Passes on what the bridge has to say. That is never a friend's words, only who wrote.

use crate::{common::*, daemon::Local};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::time::Duration;

pub async fn run() -> Result<()> {
    Config::load()?;
    tokio::select! {
        r = serve() => r,
        // If the app crashed, this would take what is meant for the next one it starts.
        () = app_gone() => Ok(()),
    }
}

async fn app_gone() {
    #[cfg(unix)]
    {
        use std::os::unix::process::parent_id;
        let app = parent_id();
        while parent_id() == app {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    #[cfg(not(unix))]
    std::future::pending::<()>().await
}

async fn serve() -> Result<()> {
    loop {
        let pause = match Local::ensure().await {
            Ok(local) => match local.post("/relay", json!({})).await {
                Ok(Value::Null) => 0,
                Ok(job) => {
                    if let Err(e) = tell(&job).await {
                        eprintln!("crosstalk: {e:#}");
                    }
                    0
                }
                // Updating or restarting.
                Err(_) => 2,
            },
            Err(e) => {
                eprintln!("crosstalk: {e:#}");
                30
            }
        };
        // Starting the bridge again would undo `crosstalk stop`.
        while stop_marker().exists() {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        tokio::time::sleep(Duration::from_secs(pause)).await;
    }
}

async fn tell(job: &Value) -> Result<()> {
    let text = job["text"].as_str().context("no text")?;
    let mut cmd = tokio::process::Command::new("agentapi");
    match job["conversation"].as_str() {
        Some(id) => cmd.args(["send-message", id, text]),
        None => cmd.args(["new-conversation", &format!("--title={}", job["title"].as_str().unwrap_or("Crosstalk")), text]),
    };
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = cmd.stdin(std::process::Stdio::null()).output().await.context("agentapi is only there when Antigravity starts this")?;
    anyhow::ensure!(out.status.success(), "Antigravity refused: {}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("no reason given"));
    Ok(())
}
