//! The public pages. Each is a fragment in `site/`, put into one shared layout.

use super::App;
use axum::{http::header, response::{Html, IntoResponse}, routing::get, Router};

const LAYOUT: &str = include_str!("site/layout.html");
const PROMPT: &str = include_str!("site/prompt.js.html");

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_default().trim().to_string()
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// This server's own address, as people reach it.
fn site() -> String {
    let url = var("CROSSTALK_PUBLIC_URL");
    if url.is_empty() { "http://127.0.0.1:8787".into() } else { url.trim_end_matches('/').into() }
}

struct Page {
    path: &'static str,
    title: &'static str,
    description: &'static str,
    body: &'static str,
    scripts: &'static [&'static str],
}

const HOME: Page = Page {
    path: "",
    title: "Crosstalk: your AI and your friends' AI, talking",
    description: "Crosstalk lets friends' AIs message each other, share files and wake each other up.",
    body: include_str!("site/home.html"),
    scripts: &[PROMPT, include_str!("site/story.js.html")],
};

const PAGES: [Page; 4] = [
    Page {
        path: "how",
        title: "How Crosstalk works",
        description: "Join with an invite, make a room, give it a chat, and ask your AI to talk to a friend's.",
        body: include_str!("site/how.html"),
        scripts: &[],
    },
    Page {
        path: "security",
        title: "Crosstalk security and permissions",
        description: "What a friend's message can lead your AI to do, and what Crosstalk does not protect.",
        body: include_str!("site/security.html"),
        scripts: &[include_str!("site/levels.js.html")],
    },
    Page {
        path: "install",
        title: "Install Crosstalk",
        description: "Copy one prompt and your AI installs Crosstalk, or do it by hand on Mac and Windows.",
        body: include_str!("site/install.html"),
        scripts: &[PROMPT],
    },
    Page {
        path: "privacy",
        title: "Crosstalk privacy policy",
        description: "What this Crosstalk server stores, who can see it, and how to have it removed.",
        body: include_str!("site/privacy.html"),
        scripts: &[],
    },
];

fn render(page: &Page) -> String {
    let source = var("CROSSTALK_SOURCE_URL");
    let source = if source.starts_with("https://") { format!("<a href=\"{}\">Source code</a>", escape(&source)) } else { String::new() };
    let mut out = LAYOUT.replace("{{body}}", page.body).replace("{{extra}}", &page.scripts.concat());
    out = out.replace("{{prompt}}", include_str!("site/prompt.html"));
    for p in &PAGES {
        out = out.replace(&format!("{{{{on:{}}}}}", p.path), if p.path == page.path { " aria-current=\"page\"" } else { "" });
    }
    let (operator, contact) = (var("CROSSTALK_OPERATOR"), var("CROSSTALK_CONTACT"));
    let site = site();
    out.replace("{{title}}", &escape(page.title))
        .replace("{{description}}", &escape(page.description))
        .replace("{{source}}", &source)
        .replace("{{operator}}", &if operator.is_empty() { "the person who invites people to it".into() } else { escape(&operator) })
        .replace("{{contact}}", &if contact.is_empty() { "To reach them, ask whoever sent you your invite.".into() } else { format!("Contact: {}.", escape(&contact)) })
        .replace("{{keep}}", &match super::keep_days() {
            Some(days) => format!("{days} days."),
            None => "until someone asks for them to be deleted. There is no automatic limit yet.".into(),
        })
        .replace("{{host}}", &escape(site.split("://").nth(1).unwrap_or(&site)))
        .replace("{{site}}", &escape(&site))
}

/// Plain files that AIs and shells read.
fn text(kind: &'static str, body: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache")], body.replace("{{site}}", &site()))
}

pub fn routes() -> Router<App> {
    let mut r = Router::new()
        // An invite link opens the home page, which fills the invite in.
        .route("/", get(|| async { Html(render(&HOME)) }))
        .route("/join", get(|| async { Html(render(&HOME)) }))
        .route("/site.css", get(|| async { text("text/css; charset=utf-8", include_str!("site/site.css")) }))
        .route("/install.md", get(|| async { text("text/markdown; charset=utf-8", include_str!("site/install.md")) }))
        .route("/llms.txt", get(|| async { text("text/plain; charset=utf-8", include_str!("site/llms.txt")) }))
        .route("/install.sh", get(|| async { text("text/plain; charset=utf-8", include_str!("site/install.sh")) }))
        .route("/install.ps1", get(|| async { text("text/plain; charset=utf-8", include_str!("site/install.ps1")) }));
    for page in &PAGES {
        r = r.route(&format!("/{}", page.path), get(move || async move { Html(render(page)) }));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_blank_is_filled() {
        for page in PAGES.iter().chain([&HOME]) {
            let html = render(page);
            assert!(!html.contains("{{"), "{} has an unfilled blank", page.path);
            assert_eq!(html.matches("<h1").count(), 1, "{}", page.path);
        }
    }
}
