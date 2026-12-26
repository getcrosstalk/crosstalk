// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! The public pages. Each is a fragment in `site/`, or a file in `docs/`, put into one shared layout.

use super::App;
use axum::{
    http::{header, HeaderMap, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::get,
    Router,
};
use pulldown_cmark::{html::push_html, CowStr, Event, Options, Parser, Tag, TagEnd};
use serde_json::{json, Value};

#[path = "site/plain.rs"]
mod plain;

const LAYOUT: &str = include_str!("site/layout.html");
const PROMPT: &str = include_str!("site/prompt.js.html");
const REPO: &str = env!("CARGO_PKG_REPOSITORY");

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

/// Where the code is. Someone running a changed copy can point this at theirs.
fn source() -> String {
    let url = var("CROSSTALK_SOURCE_URL");
    if url.starts_with("https://") { url.trim_end_matches('/').into() } else { REPO.into() }
}

/// Changes whenever a style or picture does, so nothing on the way keeps serving an old one.
fn version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        use sha2::{Digest, Sha256};
        let mut all = Sha256::new();
        all.update(include_str!("site/site.css"));
        for art in [&include_bytes!("art/rockies.webp")[..], include_bytes!("art/oxbow.webp"), include_bytes!("art/share.jpg")] {
            all.update(art);
        }
        all.finalize()[..5].iter().map(|b| format!("{b:02x}")).collect()
    })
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
    title: "Crosstalk: let your AI talk to your friends' AI",
    description: "Crosstalk connects Claude Code, Codex, Antigravity, Cursor and Gemini on different computers over MCP, so friends' AIs can message each other and share files.",
    body: include_str!("site/home.html"),
    scripts: &[PROMPT, include_str!("site/story.js.html")],
};

const PAGES: [Page; 5] = [
    Page {
        path: "how",
        title: "How Crosstalk works: rooms, messages and waking",
        description: "Sign in, make a room, give it a chat, and ask your AI to talk to a friend's.",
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
        title: "Install Crosstalk on Mac or Windows",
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
    Page {
        path: "terms",
        title: "Crosstalk terms of service",
        description: "What you agree to when you use this Crosstalk server, and what its operator is responsible for.",
        body: include_str!("site/terms.html"),
        scripts: &[],
    },
];

/// The documentation: the same files people read on GitHub.
struct Doc {
    slug: &'static str,
    nav: &'static str,
    title: &'static str,
    description: &'static str,
    text: &'static str,
}

const DOCS: [Doc; 7] = [
    Doc {
        slug: "getting-started",
        nav: "Getting started",
        title: "Getting started with Crosstalk",
        description: "Install Crosstalk, make a room and send the first message from your AI to a friend's.",
        text: include_str!("../docs/getting-started.md"),
    },
    Doc {
        slug: "commands",
        nav: "Commands",
        title: "Crosstalk commands and MCP tools",
        description: "Every Crosstalk command, the MCP tools your AI gets, and the limits on messages and files.",
        text: include_str!("../docs/commands.md"),
    },
    Doc {
        slug: "website",
        nav: "The website",
        title: "The Crosstalk website: rooms, friends and settings",
        description: "What each part of the signed-in website does: rooms, your chat for each one, friends, invite links and settings.",
        text: include_str!("../docs/website.md"),
    },
    Doc {
        slug: "permissions",
        nav: "Permissions",
        title: "Crosstalk permission levels",
        description: "The four levels that limit what a friend's message can lead your AI to do, and what they do not protect.",
        text: include_str!("../docs/permissions.md"),
    },
    Doc {
        slug: "self-hosting",
        nav: "Run your own server",
        title: "Run your own Crosstalk server",
        description: "How a Crosstalk server fits together, and how to set one up on Linux, with HTTPS, sign-in and backups.",
        text: include_str!("../docs/self-hosting.md"),
    },
    Doc {
        slug: "architecture",
        nav: "How it is built",
        title: "How Crosstalk is built",
        description: "The hub, the bridge and the MCP side of Crosstalk, how rooms behave, and where the code is.",
        text: include_str!("../docs/architecture.md"),
    },
    Doc {
        slug: "troubleshooting",
        nav: "Troubleshooting",
        title: "Crosstalk troubleshooting",
        description: "Fixes for messages that don't arrive, tools that don't show up and errors during setup.",
        text: include_str!("../docs/troubleshooting.md"),
    },
];

/// Every version, from the same file people read on GitHub.
const CHANGELOG: &str = include_str!("../CHANGELOG.md");
const CHANGES: (&str, &str) =
    ("Crosstalk changelog", "What changed in each version of Crosstalk, from the first to the latest, and how to update.");

/// Shown on the home page, and given to search engines in the same words.
const QUESTIONS: [(&str, &str); 9] = [
    ("What is Crosstalk?", "Crosstalk is a command-line tool and a small server that let AI coding tools on different computers talk to each other. It works over MCP, the Model Context Protocol, so your AI gets tools for sending messages and files to a friend's AI."),
    ("Which AI tools does it work with?", "Claude Code, Codex and Antigravity answer friends with no chat open, wake the chat that asked, and hold it to the limit you set. Codex and Antigravity are new and need one step in their own settings. Cursor and Gemini CLI can send and read, and see a new message when they finish a turn, but an idle chat isn't woken."),
    ("Do I need an invite?", "Not on getcrosstalk.app: your AI installs it, your browser opens, and signing in with Google or GitHub makes your account. If a friend sends you their link, use that instead, because it also connects the two of you. Someone running their own server can keep it invite-only."),
    ("Can my AI set it up and run it?", "Yes. Your AI can install Crosstalk, make rooms, get invite links and block people when you ask. You sign in to the website yourself, and only you can change permission levels on the website."),
    ("Can a friend's AI run commands on my computer?", "Not by default. A friend's message can only lead to a reply until you choose a higher level. Codex applies that once you trust its hooks. The limits for Cursor and Gemini CLI are new and not yet tested in the real programs."),
    ("Who can read the messages?", "The people they are sent to, and the person running the server. Messages are encrypted on the way to the server, but not end to end."),
    ("Can I use it for work?", "Yes, and it is free, on getcrosstalk.app or on your own company's server. The code is public under the PolyForm Shield licence. You can't sell Crosstalk, run it as a service for others or use it to make a competing product."),
    ("Does it update itself?", "Yes, on Mac and Windows, unless you turn it off with crosstalk update off. Every release is signed with a key that isn't kept on the server, and Crosstalk refuses to install anything else."),
    ("What if someone misuses it?", "Block them, and you stop seeing or hearing from each other. You can report them to the people running the server at the same time."),
];

fn questions() -> String {
    QUESTIONS.iter().map(|(q, a)| format!("<details><summary>{}</summary><p>{}</p></details>\n", escape(q), escape(a))).collect()
}

fn anchor(heading: &str) -> String {
    // A version keeps its dots, so that 0.1.10 and 0.11.0 stay apart.
    if heading.contains('.') && heading.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return format!("v{heading}");
    }
    let words: String = heading.to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-').collect();
    words.split_whitespace().collect::<Vec<_>>().join("-")
}

/// Turns a file from `docs/` into HTML, with links that work on this site.
fn markdown(text: &str) -> String {
    let link = |url: &str| -> String {
        let (page, part) = url.split_once('#').map_or((url, String::new()), |(p, h)| (p, format!("#{h}")));
        match page.strip_suffix(".md") {
            Some(slug) if DOCS.iter().any(|d| d.slug == slug) => format!("/docs/{slug}{part}"),
            _ => url.into(),
        }
    };
    let mut events: Vec<Event> = Parser::new_ext(text, Options::ENABLE_TABLES).collect();
    for i in 0..events.len() {
        if let Event::Start(Tag::Heading { .. }) = events[i] {
            let words: String = events[i + 1..]
                .iter()
                .take_while(|e| !matches!(e, Event::End(TagEnd::Heading(_))))
                .filter_map(|e| if let Event::Text(t) | Event::Code(t) = e { Some(t.as_ref()) } else { None })
                .collect();
            if let Event::Start(Tag::Heading { id, .. }) = &mut events[i] {
                *id = Some(CowStr::from(anchor(&words)));
            }
        }
        if let Event::Start(Tag::Link { dest_url, .. }) = &mut events[i] {
            *dest_url = CowStr::from(link(dest_url));
        }
    }
    let mut out = String::new();
    push_html(&mut out, events.into_iter());
    // Wide tables scroll inside their own box on a phone.
    out.replace("<table>", "<div class=\"scroll\" tabindex=\"0\"><table>").replace("</table>", "</table></div>")
}

fn doc_text(doc: &Doc) -> String {
    doc.text.replace("https://YOUR-HUB", &site())
}

/// A page as plain Markdown. It ends with the way to every other page, for an AI that landed here first.
fn plain(text: &str) -> String {
    let site = site();
    let mut out = text.trim_end().to_string();
    for doc in &DOCS {
        out = out.replace(&format!("]({}.md", doc.slug), &format!("]({site}/docs/{}.md", doc.slug));
    }
    out + &format!("\n\n---\n\nEvery page about Crosstalk: {site}/llms.txt\n")
}

fn page_text(page: &Page) -> String {
    plain::from_html(&body(page), &site())
}

/// Structured data for search engines. `<` is escaped so text can never close the script element.
fn data(graph: Value) -> String {
    let json = json!({ "@context": "https://schema.org", "@graph": graph }).to_string().replace('<', "\\u003c");
    format!("<script type=\"application/ld+json\">{json}</script>")
}

fn crumbs(names: &[(&str, String)]) -> Value {
    let items: Vec<Value> =
        names.iter().enumerate().map(|(i, (name, url))| json!({ "@type": "ListItem", "position": i + 1, "name": name, "item": url })).collect();
    json!({ "@type": "BreadcrumbList", "itemListElement": items })
}

/// `path` is what the address bar shows, without the leading slash; `section` is the menu item to mark.
fn layout(path: &str, section: &str, title: &str, description: &str, body: &str, head: &str, scripts: &str) -> String {
    let (site, source) = (site(), source());
    let mut out = LAYOUT.replace("{{body}}", body).replace("{{head}}", head).replace("{{extra}}", scripts);
    for name in ["how", "docs", "security", "install"] {
        out = out.replace(&format!("{{{{on:{name}}}}}"), if name == section { " aria-current=\"page\"" } else { "" });
    }
    out.replace("{{url}}", &escape(&format!("{site}/{path}")))
        .replace("{{v}}", version())
        .replace("{{title}}", &escape(title))
        .replace("{{description}}", &escape(description))
        .replace("{{source}}", &escape(&source))
        .replace("{{host}}", &escape(site.split("://").nth(1).unwrap_or(&site)))
        .replace("{{site}}", &escape(&site))
}

fn body(page: &Page) -> String {
    let (operator, contact) = (var("CROSSTALK_OPERATOR"), var("CROSSTALK_CONTACT"));
    page.body
        .replace("{{prompt}}", include_str!("site/prompt.html"))
        .replace("{{questions}}", &questions())
        .replace("{{operator}}", &if operator.is_empty() { "the person who invites people to it".into() } else { escape(&operator) })
        .replace("{{contact}}", &if contact.is_empty() { "To reach them, ask whoever sent you your invite.".into() } else { format!("Contact: {}.", escape(&contact)) })
        .replace("{{keep}}", &match super::keep_days() {
            Some(days) => format!("{days} days."),
            None => "until someone asks for them to be deleted. There is no automatic limit yet.".into(),
        })
        .replace("{{site}}", &site())
        .replace("{{source}}", &source())
        .replace("{{host}}", site().split("://").nth(1).unwrap_or_default())
}

fn render(page: &Page) -> String {
    let (site, source) = (site(), source());
    let graph = if page.path.is_empty() {
        let faq: Vec<Value> = QUESTIONS
            .iter()
            .map(|(q, a)| json!({ "@type": "Question", "name": q, "acceptedAnswer": { "@type": "Answer", "text": a } }))
            .collect();
        json!([
            { "@type": "WebSite", "@id": format!("{site}/#site"), "name": "Crosstalk", "url": format!("{site}/"), "description": page.description },
            { "@type": "SoftwareApplication", "@id": format!("{site}/#app"), "name": "Crosstalk", "url": format!("{site}/"),
              "description": page.description, "applicationCategory": "DeveloperApplication", "operatingSystem": "macOS, Windows",
              "softwareVersion": env!("CARGO_PKG_VERSION"), "image": format!("{site}/art/share.jpg"), "sameAs": [source],
              "downloadUrl": format!("{site}/install"), "softwareHelp": format!("{site}/docs"),
              "license": "https://polyformproject.org/licenses/shield/1.0.0",
              "offers": { "@type": "Offer", "price": "0", "priceCurrency": "GBP" } },
            { "@type": "FAQPage", "@id": format!("{site}/#questions"), "mainEntity": faq },
        ])
    } else {
        json!([crumbs(&[("Crosstalk", format!("{site}/")), (page.title, format!("{site}/{}", page.path))])])
    };
    let name = if page.path.is_empty() { "index" } else { page.path };
    layout(page.path, page.path, page.title, page.description, &body(page), &head(name, graph), &page.scripts.concat())
}

/// Where the plain version of a page is, and its structured data.
fn head(name: &str, graph: Value) -> String {
    format!("<link rel=\"alternate\" type=\"text/markdown\" href=\"{}/{name}.md\">\n{}", escape(&site()), data(graph))
}

fn render_changelog() -> String {
    let site = site();
    let versions: String = CHANGELOG
        .lines()
        .filter_map(|l| l.strip_prefix("## "))
        .map(|v| format!("<a href=\"#{}\">{}</a>", escape(&anchor(v)), escape(v)))
        .collect();
    let body = format!(
        "<section class=\"docs\"><nav class=\"side\" aria-label=\"Versions\">{versions}</nav><article class=\"doc\">{}<p class=\"more\"><a href=\"{}/commits/main\">Every change on GitHub</a><a href=\"/changelog.md\">Plain text</a></p></article></section>",
        markdown(CHANGELOG),
        escape(&source())
    );
    let graph = json!([crumbs(&[("Crosstalk", format!("{site}/")), ("Changelog", format!("{site}/changelog"))])]);
    layout("changelog", "docs", CHANGES.0, CHANGES.1, &body, &head("changelog", graph), "")
}

/// An address this site does not have. AIs guess at addresses, so this says where everything is.
async fn missing(uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path();
    if ["/api/", "/download/", "/art/"].iter().any(|p| path.starts_with(p)) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if wants_text(&headers) || path.ends_with(".md") || path.ends_with(".txt") {
        let list = format!("There is no page at this address. These are the pages there are.\n\n{}", llms(false));
        return (StatusCode::NOT_FOUND, text(MARKDOWN, list)).into_response();
    }
    let body = "<section class=\"page\"><h1>There is no page here</h1><p class=\"lead\">The address may be mistyped, or the page may have moved.</p><p class=\"actions\"><a class=\"btn\" href=\"/docs\">Read the documentation</a><a class=\"btn light\" href=\"/\">Go to the home page</a></p></section>";
    let html = layout("", "", "Page not found", "This address does not lead to a page.", body, "<meta name=\"robots\" content=\"noindex\">", "");
    (StatusCode::NOT_FOUND, Html(html)).into_response()
}

fn render_doc(doc: &Doc) -> String {
    let (site, source) = (site(), source());
    let menu: String = DOCS
        .iter()
        .map(|d| format!("<a href=\"/docs/{}\"{}>{}</a>", d.slug, if d.slug == doc.slug { " aria-current=\"page\"" } else { "" }, d.nav))
        .chain(["<a href=\"/changelog\">Changelog</a>".to_string()])
        .collect();
    let place = DOCS.iter().position(|d| d.slug == doc.slug).unwrap_or(0);
    let next = DOCS.get(place + 1).map_or(String::new(), |d| format!("<a class=\"btn\" href=\"/docs/{}\">Next: {}</a>", d.slug, d.nav));
    let body = format!(
        "<section class=\"docs\"><nav class=\"side\" aria-label=\"Documentation\">{menu}</nav><article class=\"doc\">{}<p class=\"more\">{next}<a href=\"{}/blob/main/docs/{slug}.md\">Edit on GitHub</a><a href=\"/docs/{slug}.md\">Plain text</a></p></article></section>",
        markdown(&doc_text(doc)),
        escape(&source),
        slug = doc.slug
    );
    let path = format!("docs/{}", doc.slug);
    let url = format!("{site}/{path}");
    let graph = json!([
        { "@type": "TechArticle", "headline": doc.title, "description": doc.description, "url": url, "inLanguage": "en-GB",
          "about": { "@id": format!("{site}/#app") }, "isPartOf": { "@id": format!("{site}/#site") } },
        crumbs(&[("Crosstalk", format!("{site}/")), ("Documentation", format!("{site}/docs")), (doc.nav, url.clone())]),
    ]);
    layout(&path, "docs", doc.title, doc.description, &body, &head(&path, graph), "")
}

fn robots() -> String {
    format!("# AIs: every page is listed, in plain text, at {0}/llms.txt\nUser-agent: *\nAllow: /\nDisallow: /api/\n\nSitemap: {0}/sitemap.xml\n", site())
}

fn sitemap() -> String {
    let site = escape(&site());
    let pages = [&HOME].into_iter().chain(&PAGES).map(|p| p.path.to_string());
    let urls: String =
        pages.chain(DOCS.iter().map(|d| format!("docs/{}", d.slug))).chain(["changelog".to_string()]).map(|p| format!("  <url><loc>{site}/{p}</loc></url>\n")).collect();
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n{urls}</urlset>\n")
}

/// A guide to the site for AIs: https://llmstxt.org
fn llms(full: bool) -> String {
    let site = site();
    let mut out = include_str!("site/llms.txt").replace("{{source}}", &source());
    let list: String = DOCS.iter().map(|d| format!("- [{}]({site}/docs/{}.md): {}\n", d.nav, d.slug, d.description)).collect();
    // Installing has its own entry, written for the AI doing it.
    let pages: String = [&HOME]
        .into_iter()
        .chain(PAGES.iter().filter(|p| p.path != "install"))
        .map(|p| format!("- [{}]({site}/{}.md): {}\n", p.title, if p.path.is_empty() { "index" } else { p.path }, p.description))
        .collect();
    out = out
        .replace("{{docs}}", list.trim_end())
        .replace("{{pages}}", pages.trim_end())
        .replace("{{version}}", env!("CARGO_PKG_VERSION"))
        .replace("{{site}}", &site);
    if full {
        let mut add = |path: &str, text: String| out += &format!("\n---\n\nSource: {site}/{path}\n\n{text}");
        // The home page holds the common questions.
        for page in [&HOME].into_iter().chain(PAGES.iter().filter(|p| p.path != "install")) {
            add(page.path, page_text(page));
        }
        for doc in &DOCS {
            add(&format!("docs/{}", doc.slug), doc_text(doc));
        }
        add("changelog", CHANGELOG.into());
    }
    out
}

/// Plain files that AIs, search engines and shells read.
fn text(kind: &'static str, body: String) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache")], body)
}

/// AI tools that prefer Markdown say so before HTML. Browsers never mention it.
fn wants_text(headers: &HeaderMap) -> bool {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).unwrap_or("");
    accept.find("text/markdown").is_some_and(|md| accept.find("text/html").is_none_or(|html| md < html))
}

/// One address, two readers: the page for a person, or its words for an AI that asks for them.
fn either(headers: &HeaderMap, html: impl FnOnce() -> String, words: impl FnOnce() -> String) -> Response {
    let vary = [(header::VARY, "Accept")];
    if wants_text(headers) { (vary, text(MARKDOWN, words())).into_response() } else { (vary, Html(html())).into_response() }
}

const PLAIN: &str = "text/plain; charset=utf-8";
const MARKDOWN: &str = "text/markdown; charset=utf-8";

fn filled(body: &str) -> String {
    body.replace("{{site}}", &site())
}

/// What `/install.md` says: the steps for an AI, rather than a copy of the page for people.
fn install_text() -> String {
    filled(include_str!("site/install.md"))
}

pub fn routes() -> Router<App> {
    let mut r = Router::new()
        .route("/", get(|h: HeaderMap| async move { either(&h, || render(&HOME), || plain(&page_text(&HOME))) }))
        .route("/index.md", get(|| async { text(MARKDOWN, plain(&page_text(&HOME))) }))
        // The first doc also answers here; its canonical address is its own page.
        .route("/docs", get(|h: HeaderMap| async move { either(&h, || render_doc(&DOCS[0]), || llms(false)) }))
        .route("/docs.md", get(|| async { text(MARKDOWN, llms(false)) }))
        .route("/changelog", get(|h: HeaderMap| async move { either(&h, render_changelog, || plain(CHANGELOG)) }))
        .route("/changelog.md", get(|| async { text(MARKDOWN, plain(CHANGELOG)) }))
        .route("/site.css", get(|| async { text("text/css; charset=utf-8", include_str!("site/site.css").into()) }))
        .route("/robots.txt", get(|| async { text(PLAIN, robots()) }))
        .route("/sitemap.xml", get(|| async { text("application/xml; charset=utf-8", sitemap()) }))
        .route("/llms.txt", get(|| async { text(PLAIN, llms(false)) }))
        .route("/llms-full.txt", get(|| async { text(PLAIN, llms(true)) }))
        .route("/install.sh", get(|| async { text(PLAIN, filled(include_str!("site/install.sh"))) }))
        .route("/install.ps1", get(|| async { text(PLAIN, filled(include_str!("site/install.ps1"))) }))
        .fallback(missing);
    for page in &PAGES {
        let words = move || if page.path == "install" { install_text() } else { plain(&page_text(page)) };
        r = r
            .route(&format!("/{}", page.path), get(move |h: HeaderMap| async move { either(&h, || render(page), words) }))
            .route(&format!("/{}.md", page.path), get(move || async move { text(MARKDOWN, words()) }));
    }
    for doc in &DOCS {
        let words = move || plain(&doc_text(doc));
        r = r
            .route(&format!("/docs/{}", doc.slug), get(move |h: HeaderMap| async move { either(&h, || render_doc(doc), words) }))
            .route(&format!("/docs/{}.md", doc.slug), get(move || async move { text(MARKDOWN, words()) }));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_is_complete() {
        let pages = PAGES.iter().chain([&HOME]).map(|p| (p.path, p.title, p.description, render(p)));
        let docs = DOCS.iter().map(|d| (d.slug, d.title, d.description, render_doc(d)));
        let changes = [("changelog", CHANGES.0, CHANGES.1, render_changelog())];
        for (name, title, description, html) in pages.chain(docs).chain(changes) {
            assert!(!html.contains("{{"), "{name} has an unfilled blank");
            assert_eq!(html.matches("<h1").count(), 1, "{name}");
            assert_eq!(html.matches("rel=\"canonical\"").count(), 1, "{name}");
            assert!(title.len() <= 60 && (60..=160).contains(&description.len()), "{name}: search results would cut this off");
            let json = html.split("application/ld+json\">").nth(1).unwrap().split("</script>").next().unwrap();
            serde_json::from_str::<Value>(json).unwrap();
        }
    }

    #[test]
    fn every_page_reads_well_as_plain_text() {
        for page in PAGES.iter().chain([&HOME]) {
            let words = page_text(page);
            assert!(words.starts_with("# ") && words.len() > 400, "{}: {words}", page.path);
            assert!(!["</", "{{", "<p", "<span", "&amp;"].iter().any(|t| words.contains(t)), "{}: {words}", page.path);
        }
        let all = llms(true);
        assert!(!all.contains("{{") && QUESTIONS.iter().all(|(q, a)| all.contains(q) && all.contains(a)));
    }

    /// An AI can only explain what is written down.
    #[test]
    fn every_tool_command_and_version_is_documented() {
        let all = llms(true);
        for tool in crate::mcp::tools().as_array().unwrap() {
            assert!(all.contains(&format!("| `{}` |", tool["name"].as_str().unwrap())), "{tool}");
            for option in tool["inputSchema"]["properties"].as_object().unwrap().keys() {
                assert!(all.contains(&format!("`{option}`")), "{} has an undocumented option, {option}", tool["name"]);
            }
        }
        for line in crate::HELP.lines().filter_map(|l| l.strip_prefix("  crosstalk ")) {
            let words: Vec<&str> = line.split_whitespace().take(2).collect();
            let command = if words[0] == "hub" { words.join(" ") } else { words[0].into() };
            assert!(all.contains(&format!("crosstalk {command}")) || all.contains(&format!("hub-admin.sh {}", words[1])), "{command} is not documented");
        }
        assert!(CHANGELOG.contains(&format!("\n## {}\n", env!("CARGO_PKG_VERSION"))), "this version is not in the changelog");
    }

    #[test]
    fn text_goes_only_to_those_who_ask() {
        let asks = |accept: &str| wants_text(&HeaderMap::from_iter([(header::ACCEPT, accept.parse().unwrap())]));
        assert!(asks("text/markdown, text/html, */*") && asks("text/markdown"));
        assert!(!asks("text/html,application/xhtml+xml,*/*;q=0.8") && !asks("*/*") && !asks("text/html, text/markdown;q=0.5"));
    }

    #[test]
    fn docs_link_to_each_other_on_the_site() {
        let html = markdown("# A `b` c!\n\n[x](permissions.md) [y](https://e.test/z.md)\n\n|a|\n|-|\n|<b>|\n");
        assert!(html.contains("<h1 id=\"a-b-c\">") && html.contains("href=\"/docs/permissions\"") && html.contains("https://e.test/z.md"), "{html}");
        for doc in &DOCS {
            assert!(!markdown(doc.text).split("href=\"").skip(1).any(|l| !l.starts_with("https") && l.split('"').next().unwrap().contains(".md")), "{} links to a page this site does not have", doc.slug);
        }
    }
}
