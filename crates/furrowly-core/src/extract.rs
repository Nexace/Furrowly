//! HTML main-content extraction.
//!
//! Input is untrusted web content. Nothing in it is executed or interpreted as
//! instructions: scripts, event handlers, iframes and unsafe link schemes are
//! dropped, and text that merely reads like a prompt is kept as plain data.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use dom_query::{Document, Matcher};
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
    /// `<html lang>`, else `<meta http-equiv="content-language">`, lowercase.
    #[serde(default)]
    pub lang: Option<String>,
    /// Publication time in Unix seconds; unparseable or future dates are dropped.
    #[serde(default)]
    pub published_at: Option<i64>,
    /// Meta description, whitespace collapsed, at most 500 chars.
    #[serde(default)]
    pub description: Option<String>,
}

/// How much of a page to keep and clean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shape {
    pub only_main_content: bool,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub remove_base64_images: bool,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            only_main_content: true,
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            remove_base64_images: true,
        }
    }
}

/// Why shaping a page failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShapeError {
    #[error("invalid CSS selector: {0}")]
    BadSelector(String),
}

/// Extracted content and the cleaned HTML it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShapedPage {
    pub extracted: Extracted,
    pub html: String,
}

/// Most links taken from one page.
pub const MAX_LINKS_PER_PAGE: usize = 500;

/// Elements removed by [`shape_html`] together with their content.
const SHAPED_DROP: &str = "script, style, noscript, template, iframe, object, embed";

/// Elements removed with their content: executable, embedded or non-content.
const DROP: &str = "script, style, iframe, frame, frameset, object, embed, applet, noscript, \
                    template, link, meta, base, svg, math, canvas, audio, video, source, track";

/// Extract the main content of `html`; relative links resolve against `base`.
/// Never panics and never fails: unparseable or empty pages give empty output.
pub fn extract(html: &str, base: &Url) -> Extracted {
    extract_article(html, base).0
}

/// Main content and its sanitized HTML, computed in one pass.
fn extract_article(html: &str, base: &Url) -> (Extracted, String) {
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

    let content = sanitize(&content, base);
    let markdown = to_markdown(&content);
    let text = strip_markdown(&markdown);
    let extracted = Extracted {
        title: page_title(html, base, title),
        markdown,
        text,
    };
    (extracted, content)
}

/// First non-empty of the Readability title, `<title>` and `<h1>`, else the host.
fn page_title(html: &str, base: &Url, readability_title: String) -> String {
    let doc = Document::from(html);
    [
        readability_title,
        doc.select("title").text().to_string(),
        doc.select("h1").first().text().to_string(),
    ]
    .iter()
    .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
    .find(|t| !t.is_empty())
    .unwrap_or_else(|| base.host_str().unwrap_or(base.as_str()).to_owned())
}

/// Clean `html` for API clients: drop [`SHAPED_DROP`] elements, `exclude_tags`
/// matches and, when `include_tags` is set, everything that does not match it.
/// Event handlers, `srcdoc` and `javascript:` URLs are always removed, and so
/// are `data:` image sources when `remove_base64_images` is set.
pub fn shape_html(html: &str, shape: &Shape) -> Result<String, ShapeError> {
    let exclude = matcher(&shape.exclude_tags)?;
    let include = matcher(&shape.include_tags)?;
    let doc = Document::from(html);
    if let Some(exclude) = &exclude {
        doc.select_matcher(exclude).remove();
    }
    let doc = match include {
        Some(include) => {
            let mut body = String::new();
            for node in doc.select_matcher(&include).nodes() {
                body.push_str(&node.html());
            }
            Document::from(format!("<html><body>{body}</body></html>"))
        }
        None => doc,
    };
    doc.select(SHAPED_DROP).remove();
    scrub_attrs(&doc, shape.remove_base64_images);
    Ok(doc.html().to_string())
}

/// Parse a tag list as one selector list, reporting the selector that is invalid.
fn matcher(tags: &[String]) -> Result<Option<Matcher>, ShapeError> {
    if tags.is_empty() {
        return Ok(None);
    }
    let joined = tags.join(",");
    match Matcher::new(&joined) {
        Ok(matcher) => Ok(Some(matcher)),
        Err(_) => Err(ShapeError::BadSelector(
            tags.iter()
                .find(|tag| Matcher::new(tag).is_err())
                .cloned()
                .unwrap_or(joined),
        )),
    }
}

/// Remove event handlers, `srcdoc`, unsafe URL attributes and, if asked,
/// `data:` image sources.
fn scrub_attrs(doc: &Document, remove_base64_images: bool) {
    for node in doc.select("*").nodes() {
        for attr in node.attrs() {
            let name: &str = &attr.name.local;
            let lower = name.to_ascii_lowercase();
            let unsafe_url = matches!(
                lower.as_str(),
                "href" | "src" | "action" | "formaction" | "xlink:href"
            ) && is_script_url(&attr.value);
            let base64 = remove_base64_images
                && (lower == "src" || lower == "xlink:href")
                && is_data_url(&attr.value);
            if lower.starts_with("on") || lower == "srcdoc" || unsafe_url || base64 {
                node.remove_attr(name);
            }
        }
    }
}

/// Whether a URL value uses a script scheme, ignoring case, leading whitespace
/// and control characters, and tabs or newlines inside the scheme.
fn is_script_url(value: &str) -> bool {
    let cleaned: String = value
        .trim_start_matches(|c: char| c.is_ascii_whitespace() || c.is_ascii_control())
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let scheme = cleaned.split(':').next().unwrap_or_default();
    scheme.eq_ignore_ascii_case("javascript") || scheme.eq_ignore_ascii_case("vbscript")
}

/// Whether a URL value is a `data:` URL, ignoring case and leading whitespace.
fn is_data_url(value: &str) -> bool {
    value
        .trim_start()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
}

/// Shape `html` and extract it: main content when asked, the whole body
/// otherwise. `html` of the result is always the cleaned HTML.
pub fn shaped_extract(html: &str, base: &Url, shape: &Shape) -> Result<ShapedPage, ShapeError> {
    let shaped = shape_html(html, shape)?;
    if shape.only_main_content {
        let (extracted, html) = extract_article(&shaped, base);
        return Ok(ShapedPage { extracted, html });
    }

    let body = Document::from(shaped.as_str())
        .select("body")
        .inner_html()
        .to_string();
    let markdown = to_markdown(&body);
    let text = strip_markdown(&markdown);
    let extracted = Extracted {
        title: page_title(&shaped, base, String::new()),
        markdown,
        text,
    };
    Ok(ShapedPage {
        extracted,
        html: shaped,
    })
}

/// Crawl signals of `html`; relative URLs resolve against `base`.
/// Unparseable pages give empty signals, never a panic.
pub fn page_signals(html: &str, base: &Url) -> PageSignals {
    let doc = Html::parse_document(html);
    // These static selectors are valid; if one were not, it would yield nothing.
    let (Ok(anchor), Ok(meta), Ok(link), Ok(root), Ok(itemprop), Ok(time), Ok(script)) = (
        Selector::parse("a[href]"),
        Selector::parse("meta"),
        Selector::parse("link[rel][href]"),
        Selector::parse("html"),
        Selector::parse(r#"[itemprop="datePublished"]"#),
        Selector::parse("article time[datetime]"),
        Selector::parse("script[type]"),
    ) else {
        return PageSignals::default();
    };

    let now = unix_now();
    let mut signals = PageSignals::default();
    let (
        mut article_date,
        mut named_date,
        mut named_description,
        mut og_description,
        mut meta_lang,
    ) = (None, None, None, None, None);
    for tag in doc.select(&meta) {
        let attr = tag.value();
        let content = attr.attr("content").unwrap_or_default();
        let name = attr.attr("name").unwrap_or_default();
        let property = attr.attr("property").unwrap_or_default();
        if name.eq_ignore_ascii_case("robots") {
            signals.noindex |= has_token(content, "noindex");
            signals.nofollow |= has_token(content, "nofollow");
        }
        if property.eq_ignore_ascii_case("article:published_time") {
            article_date = article_date.or_else(|| parse_published(content, now));
        }
        if is_date_name(name) {
            named_date = named_date.or_else(|| parse_published(content, now));
        }
        if name.eq_ignore_ascii_case("description") {
            named_description = named_description.or_else(|| clean_description(content));
        } else if property.eq_ignore_ascii_case("og:description") {
            og_description = og_description.or_else(|| clean_description(content));
        }
        if attr
            .attr("http-equiv")
            .is_some_and(|value| value.eq_ignore_ascii_case("content-language"))
        {
            meta_lang = meta_lang.or_else(|| language(content));
        }
    }

    // Publication date, first source wins: article meta, named date meta,
    // microdata, JSON-LD, then the first time element in an article.
    let mut published = article_date.or(named_date);
    if published.is_none() {
        published = doc.select(&itemprop).find_map(|tag| {
            let attr = tag.value();
            parse_published(attr.attr("content").or_else(|| attr.attr("datetime"))?, now)
        });
    }
    if published.is_none() {
        published = doc.select(&script).find_map(|tag| {
            let attr = tag.value();
            if !attr
                .attr("type")
                .is_some_and(|value| value.eq_ignore_ascii_case("application/ld+json"))
            {
                return None;
            }
            let json: serde_json::Value =
                serde_json::from_str(&tag.text().collect::<String>()).ok()?;
            let date = json
                .get("datePublished")
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    json.get("@graph")?
                        .as_array()?
                        .iter()
                        .find_map(|node| node.get("datePublished")?.as_str())
                });
            parse_published(date?, now)
        });
    }
    if published.is_none() {
        published = doc
            .select(&time)
            .find_map(|tag| parse_published(tag.value().attr("datetime")?, now));
    }
    signals.published_at = published;
    signals.description = named_description.or(og_description);
    signals.lang = doc
        .select(&root)
        .next()
        .and_then(|tag| tag.value().attr("lang"))
        .and_then(language)
        .or(meta_lang);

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

/// Whether a meta `name` is one of the publication-date names.
fn is_date_name(name: &str) -> bool {
    ["date", "pubdate", "publish-date", "dc.date"]
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// Normalize a language tag: trimmed, lowercase, `_` as `-`; empty is `None`.
fn language(value: &str) -> Option<String> {
    let value = value.trim().to_lowercase().replace('_', "-");
    (!value.is_empty()).then_some(value)
}

/// Collapse whitespace and cap at 500 chars; empty is `None`.
fn clean_description(text: &str) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = text.chars().take(500).collect();
    (!text.is_empty()).then_some(text)
}

/// Parse an RFC 3339, `YYYY-MM-DDTHH:MM:SS` (UTC) or `YYYY-MM-DD` (UTC
/// midnight) time; `None` when unparseable or more than a day after `now`.
fn parse_published(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    let at = if let Ok(time) = DateTime::parse_from_rfc3339(value) {
        time.timestamp()
    } else if let Ok(time) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S") {
        time.and_utc().timestamp()
    } else {
        NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .ok()?
            .and_hms_opt(0, 0, 0)?
            .and_utc()
            .timestamp()
    };
    (at <= now.saturating_add(86_400)).then_some(at)
}

/// Current Unix time in seconds; 0 if the system clock is before the epoch.
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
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
