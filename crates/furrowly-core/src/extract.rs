//! HTML main-content extraction.
//!
//! Input is untrusted web content. Nothing in it is executed or interpreted as
//! instructions: scripts, event handlers, iframes and unsafe link schemes are
//! dropped, and text that merely reads like a prompt is kept as plain data.

use std::collections::HashSet;

use dom_query::Document;
use dom_smoothie::Readability;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::urlnorm::canonicalize;

/// Main content of a page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extracted {
    pub title: String,
    pub markdown: String,
    pub text: String,
}

/// Crawl signals of a page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSignals {
    pub links: Vec<Url>,
    pub noindex: bool,
    pub nofollow: bool,
    pub canonical: Option<Url>,
    pub feeds: Vec<Url>,
}

/// Most links taken from one page.
pub const MAX_LINKS_PER_PAGE: usize = 500;

/// Elements removed with their content: executable, embedded or non-content.
const DROP: &str = "script, style, iframe, frame, frameset, object, embed, applet, noscript, \
                    template, link, meta, base, svg, math, canvas, audio, video, source, track";

/// Extract the main content of `html`; relative links resolve against `base`.
/// Never panics and never fails: unparseable or empty pages give empty output.
pub fn extract(html: &str, base: &Url) -> Extracted {
    let article = Readability::new(html, Some(base.as_str()), None)
        .and_then(|mut r| r.parse())
        .ok()
        .filter(|a| !a.text_content.trim().is_empty());
    // Fall back to the whole <body> when Readability finds no main content.
    let (title, content) = match article {
        Some(a) => (a.title, a.content.to_string()),
        None => (
            String::new(),
            Document::from(html).select("body").inner_html().to_string(),
        ),
    };

    let markdown = to_markdown(&sanitize(&content, base));
    let text = strip_markdown(&markdown);
    let doc = Document::from(html);
    let title = [
        title,
        doc.select("title").text().to_string(),
        doc.select("h1").first().text().to_string(),
    ]
    .iter()
    .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
    .find(|t| !t.is_empty())
    .unwrap_or_else(|| base.host_str().unwrap_or(base.as_str()).to_owned());
    Extracted {
        title,
        markdown,
        text,
    }
}

/// Crawl signals of `html`; relative URLs resolve against `base`.
/// Unparseable pages give empty signals, never a panic.
pub fn page_signals(html: &str, base: &Url) -> PageSignals {
    let doc = Html::parse_document(html);
    // These static selectors are valid; if one were not, it would yield nothing.
    let (Ok(anchor), Ok(meta), Ok(link)) = (
        Selector::parse("a[href]"),
        Selector::parse("meta[name=robots]"),
        Selector::parse("link[rel][href]"),
    ) else {
        return PageSignals::default();
    };

    let mut signals = PageSignals::default();
    for tag in doc.select(&meta) {
        let content = tag.value().attr("content").unwrap_or_default();
        signals.noindex |= has_token(content, "noindex");
        signals.nofollow |= has_token(content, "nofollow");
    }

    let mut seen = HashSet::new();
    for tag in doc.select(&anchor) {
        if signals.nofollow || signals.links.len() >= MAX_LINKS_PER_PAGE {
            break;
        }
        let attr = tag.value();
        if has_token(attr.attr("rel").unwrap_or_default(), "nofollow") {
            continue;
        }
        if let Some(url) = resolved(attr.attr("href").unwrap_or_default(), base)
            && seen.insert(url.clone())
        {
            signals.links.push(url);
        }
    }

    for tag in doc.select(&link) {
        let attr = tag.value();
        let href = attr.attr("href").unwrap_or_default();
        let rel = attr.attr("rel").unwrap_or_default();
        if signals.canonical.is_none() && has_token(rel, "canonical") {
            signals.canonical = resolved(href, base);
        }
        let is_feed = attr.attr("type").is_some_and(|kind| {
            let mime = kind.split_once(';').map_or(kind, |(mime, _)| mime);
            mime.trim().eq_ignore_ascii_case("application/rss+xml")
                || mime.trim().eq_ignore_ascii_case("application/atom+xml")
        });
        if is_feed
            && let Some(url) = resolved(href, base)
            && !signals.feeds.contains(&url)
        {
            signals.feeds.push(url);
        }
    }
    signals
}

/// Whether a comma- or whitespace-separated token list contains `token`.
fn has_token(list: &str, token: &str) -> bool {
    list.split(|c: char| c == ',' || c.is_ascii_whitespace())
        .any(|word| word.eq_ignore_ascii_case(token))
}

/// Resolve `href` against `base` and canonicalize it; only http(s) survive.
fn resolved(href: &str, base: &Url) -> Option<Url> {
    let url = base.join(href.trim()).ok()?;
    canonicalize(url.as_str()).ok()
}

/// Remove active content, drop event handlers and unsafe URLs, absolutize links.
fn sanitize(content: &str, base: &Url) -> String {
    let doc = Document::from(content);
    doc.select(DROP).remove();
    for node in doc.select("*").nodes() {
        for attr in node.attrs() {
            let name: &str = &attr.name.local;
            if name.starts_with("on") {
                node.remove_attr(name);
            } else if matches!(name, "href" | "src") {
                match safe_url(&attr.value, base) {
                    Some(url) => node.set_attr(name, &url),
                    None => node.remove_attr(name),
                }
            } else if matches!(name, "srcset" | "style" | "formaction" | "action") {
                node.remove_attr(name);
            }
        }
    }
    doc.select("body").inner_html().to_string()
}

/// Resolve `value` against `base`; only http(s) and mailto survive.
fn safe_url(value: &str, base: &Url) -> Option<String> {
    let url = base.join(value.trim()).ok()?;
    matches!(url.scheme(), "http" | "https" | "mailto").then(|| url.into())
}

fn to_markdown(html: &str) -> String {
    // shortcut: a conversion error yields empty output, it is not surfaced.
    htmd::convert(html).unwrap_or_default().trim().to_owned()
}

/// Plain text of the Markdown that [`to_markdown`] produces: no heading,
/// emphasis, list or quote markers, no code fences, and links keep only their
/// label.
fn strip_markdown(md: &str) -> String {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in md.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        } else if in_fence {
            out.push(line.to_owned());
        } else if let Some(text) = strip_block(trimmed) {
            out.push(text);
        }
    }
    out.join("\n")
}

/// Strip block markers from one non-code line; `None` drops the line.
fn strip_block(mut line: &str) -> Option<String> {
    loop {
        let rest = line
            .trim_start_matches('#')
            .strip_prefix(' ')
            .filter(|_| line.starts_with('#'))
            .or_else(|| line.strip_prefix("> "))
            .or_else(|| line.strip_prefix(">"))
            .or_else(|| ["* ", "- ", "+ "].iter().find_map(|m| line.strip_prefix(m)))
            .or_else(|| {
                let digits = line.trim_start_matches(|c: char| c.is_ascii_digit());
                digits
                    .strip_prefix(". ")
                    .filter(|_| digits.len() < line.len())
            });
        match rest {
            Some(r) => line = r.trim_start(),
            None => break,
        }
    }
    // Horizontal rules and table separator rows carry no text.
    if line
        .chars()
        .all(|c| matches!(c, '*' | '-' | '_' | '|' | ':' | ' '))
    {
        return None;
    }
    let line = line
        .trim_matches(|c| c == '|' || c == ' ')
        .replace(" | ", "  ");
    Some(strip_inline(&line))
}

/// Drop link/image syntax but keep labels, drop emphasis and code markers, and
/// unescape backslash escapes. Single pass, no recursion, linear time: htmd
/// escapes literal `[`, `]`, `(`, `)` in text, so an unescaped `[` only opens a
/// label, and `](` starts a destination that ends at the first unescaped `)`.
/// Text inside code spans is kept verbatim (htmd does not escape it).
fn strip_inline(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut in_code = false;
    // Once a destination scan finds no `)`, no later scan can succeed either.
    let mut no_close_left = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        i += 1;
        if c == '`' {
            in_code = !in_code;
        } else if in_code {
            out.push(c);
        } else {
            match c {
                '\\' if next.is_some_and(|n| n.is_ascii_punctuation()) => {
                    out.extend(next);
                    i += 1;
                }
                '*' | '[' => {}
                '!' if next == Some('[') => {}
                '~' | '_' if next == Some(c) => i += 1,
                ']' if next == Some('(') && !no_close_left => {
                    let mut j = i + 1;
                    while j < chars.len() && chars[j] != ')' {
                        j += if chars[j] == '\\' { 2 } else { 1 };
                    }
                    if j < chars.len() {
                        i = j + 1;
                    } else {
                        no_close_left = true;
                    }
                }
                _ => out.push(c),
            }
        }
    }
    out
}
