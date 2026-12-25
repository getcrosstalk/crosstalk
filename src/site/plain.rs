// Copyright 2026 Crosstalk (https://getcrosstalk.app)
// Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.

//! Turns this site's own pages into plain Markdown, for AIs and anyone else who wants only the words.

/// Elements with nothing to read in them: pictures, controls and page furniture.
const SILENT: [&str; 6] = ["svg", "button", "form", "nav", "script", "style"];

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    tag[start..].split('"').next()
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&nbsp;", " ").replace("&amp;", "&")
}

fn blank_line(out: &mut String) {
    out.truncate(out.trim_end().len());
    if !out.is_empty() {
        out.push_str("\n\n");
    }
}

/// Only for the fragments in this folder, whose tags are always closed. Elements marked `data-human`
/// are left out, because they only make sense to someone looking at them.
pub fn from_html(html: &str, site: &str) -> String {
    let mut out = String::new();
    let mut skipping: Option<(&str, usize)> = None;
    let mut links: Vec<(String, bool)> = vec![];
    let (mut pre, mut rest) = (false, html);
    while !rest.is_empty() {
        let Some(tag) = rest.strip_prefix('<') else {
            let end = rest.find('<').unwrap_or(rest.len());
            let words = unescape(&rest[..end]);
            rest = &rest[end..];
            if skipping.is_some() {
            } else if pre {
                out.push_str(&words);
            } else {
                if words.starts_with(char::is_whitespace) && !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
                out.push_str(&words.split_whitespace().collect::<Vec<_>>().join(" "));
                if words.ends_with(char::is_whitespace) && !words.trim().is_empty() {
                    out.push(' ');
                }
            }
            continue;
        };
        let end = tag.find('>').unwrap_or(tag.len() - 1);
        rest = &tag[end + 1..];
        let tag = &tag[..end];
        let (closing, tag) = tag.strip_prefix('/').map_or((false, tag), |t| (true, t));
        let name = tag.split_whitespace().next().unwrap_or("");
        if let Some((skipped, depth)) = &mut skipping {
            if name == *skipped {
                *depth = if closing { *depth - 1 } else { *depth + 1 };
                if *depth == 0 {
                    skipping = None;
                }
            }
            continue;
        }
        if !closing && (SILENT.contains(&name) || tag.contains("aria-hidden=\"true\"") || tag.contains(" data-human")) {
            skipping = Some((name, 1));
            continue;
        }
        match (name, closing) {
            ("h1", false) => { blank_line(&mut out); out.push_str("# ") }
            ("h2", false) => { blank_line(&mut out); out.push_str("## ") }
            ("h3" | "summary", false) => { blank_line(&mut out); out.push_str("### ") }
            ("li", false) if !rest.trim_start().starts_with("<h3") => {
                out.truncate(out.trim_end().len());
                let in_list = out.rsplit('\n').next().is_some_and(|line| line.starts_with("- "));
                out.push_str(if in_list { "\n- " } else { "\n\n- " });
            }
            ("dt", false) => { blank_line(&mut out); out.push_str("**") }
            ("dt", true) => out.push_str(".** "),
            ("dd", false) => {}
            ("b" | "strong", _) => out.push_str("**"),
            ("code", _) => out.push('`'),
            ("pre", false) => { blank_line(&mut out); out.push_str("```\n"); pre = true }
            ("pre", true) => { out.push_str("\n```\n\n"); pre = false }
            ("a", false) => {
                let href = attribute(tag, "href").unwrap_or("");
                let href = if href.starts_with('/') { format!("{site}{href}") } else { href.into() };
                // A card or button is a link around whole blocks, so its address goes after them.
                let block = tag.contains("class=\"card") || tag.contains("class=\"btn");
                if block { blank_line(&mut out) } else { out.push('[') }
                links.push((href, block));
            }
            ("a", true) => match links.pop() {
                Some((href, true)) => { out.truncate(out.trim_end().len()); out.push_str(&format!(" {href}\n\n")) }
                Some((href, false)) => out.push_str(&format!("]({href})")),
                None => {}
            },
            ("span", _) => {}
            _ => blank_line(&mut out),
        }
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn keeps_the_words_and_drops_the_furniture() {
        let html = "<section><h1><span class=\"ln\"><span>You set</span></span> <span>the limit</span></h1>\n<p>Read <a href=\"/docs\">the  docs</a> &amp; <b>go</b>.</p>\
            <form><p>Copy</p></form><div data-human>x<div>y</div>z</div><ul><li>one</li>\n<li>two</li></ul><dl><div><dt>Files</dt><dd>15 MB</dd></div></dl>\
            <a class=\"card\" href=\"/how\"><h3>How</h3><p>It works.</p></a><pre>a \"b\"\n  c</pre></section>";
        assert_eq!(
            super::from_html(html, "https://e.test"),
            "# You set the limit\n\nRead [the docs](https://e.test/docs) & **go**.\n\n- one\n- two\n\n**Files.** 15 MB\n\n### How\n\nIt works. https://e.test/how\n\n```\na \"b\"\n  c\n```\n"
        );
    }
}
