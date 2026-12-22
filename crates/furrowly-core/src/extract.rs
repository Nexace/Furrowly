//! HTML main-content extraction.
//!
//! Input is untrusted web content. Nothing in it is executed or interpreted as
//! instructions: scripts, event handlers, iframes and unsafe link schemes are
//! dropped, and text that merely reads like a prompt is kept as plain data.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use dom_query::{Document, Matcher, NodeRef};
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
    #[error("page is too large or too deeply nested to shape")]
    TooLarge,
}

/// Extracted content and the cleaned HTML it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShapedPage {
    pub extracted: Extracted,
    pub html: String,
}

/// Most links taken from one page.
pub const MAX_LINKS_PER_PAGE: usize = 500;

/// Largest page [`shape_html`] accepts.
pub const MAX_SHAPE_INPUT_BYTES: usize = 5 * 1024 * 1024;
/// Largest HTML [`shape_html`] assembles from `include_tags` matches.
pub const MAX_SHAPE_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// Deepest element nesting [`shape_html`] accepts.
pub const MAX_SHAPE_DEPTH: usize = 512;
/// Most selectors in `include_tags` and `exclude_tags` together, and longest one.
const MAX_SELECTORS: usize = 32;
/// Feed links kept per page; the crawler follows 5 of them.
const MAX_FEEDS: usize = 16;
pub(crate) const MAX_SELECTOR_BYTES: usize = 256;

/// Elements removed with their content: executable, embedded or non-content.
const DROP: &str = "script, style, iframe, frame, frameset, object, embed, applet, noscript, \
                    template, link, meta, base, svg, math, canvas, audio, video, source, track";

/// Attributes removed outright (every `on*` handler goes too).
const STRIP_ATTRS: [&str; 8] = [
    "srcdoc",
    "style",
    "srcset",
    "poster",
    "background",
    "ping",
    "formaction",
    "action",
];

/// Attributes holding a URL.
const URL_ATTRS: [&str; 6] = ["href", "src", "xlink:href", "data", "cite", "longdesc"];

/// Extract the main content of `html`; relative links resolve against `base`.
/// Never panics and never fails: unparseable or empty pages give empty output.
pub fn extract(html: &str, base: &Url) -> Extracted {
    extract_article(html, base, true).0
}

/// Main content and its sanitized HTML, computed in one pass.
fn extract_article(html: &str, base: &Url, remove_base64_images: bool) -> (Extracted, String) {
    let article = Readability::new(html, Some(base.as_str()), None)
        .and_then(|mut r| r.parse())
        .ok()
        .filter(|a| !a.text_content.trim().is_empty());
    // Fall back to the whole <body> when Readability finds no main content.
    let (title, content) = match article {
        Some(a) => {
            let content = main_fallback(html, a.length).unwrap_or_else(|| a.content.to_string());
            (a.title, content)
        }
        None => (
            String::new(),
            Document::from(html).select("body").inner_html().to_string(),
        ),
    };

    let content = sanitize(&content, base, remove_base64_images);
    let markdown = to_markdown(&content);
    let text = strip_markdown(&markdown);
    let extracted = Extracted {
        title: page_title(html, base, title),
        markdown,
        text,
    };
    (extracted, content)
}

/// Readability can keep one block and drop the rest of a marked main container
/// (a docs `#main` with many sections, or a home page's headline list). When it
/// kept less than half of that container's text, return the container's HTML
/// instead; it still goes through [`sanitize`]. Pages without a marked container
/// keep the Readability result.
fn main_fallback(html: &str, readability_len: usize) -> Option<String> {
    let doc = Document::from(html);
    doc.select(DROP).remove();
    let (container, container_len) = main_container(&doc)?;
    if readability_len * 2 >= container_len {
        return None;
    }
    let content = container.inner_html().to_string();
    (!content.trim().is_empty()).then_some(content)
}

/// The first non-empty marked main container: `<main>`, `[role=main]`, `#main`,
/// `#content`, else the closest common ancestor of all `<article>` elements.
fn main_container(doc: &Document) -> Option<(NodeRef<'_>, usize)> {
    for selector in ["main", "[role=main]", "#main", "#content"] {
        if let Some(node) = doc.select(selector).nodes().first() {
            let text = node.text();
            if text.chars().any(|c| !c.is_whitespace()) {
                return Some((*node, text.chars().count()));
            }
        }
    }
    let articles = doc.select("article");
    let nodes = articles.nodes();
    match nodes.len() {
        0 => None,
        1 => {
            let node = nodes[0];
            Some((node, node.text().chars().count()))
        }
        _ => {
            let first = nodes[0];
            let last = nodes[nodes.len() - 1];
            let first_ancestors: HashSet<_> = std::iter::once(first.id)
                .chain(first.ancestors_it(None).map(|node| node.id))
                .collect();
            let container = std::iter::once(last)
                .chain(last.ancestors_it(None))
                .find(|node| first_ancestors.contains(&node.id))?;
            (container.is_element() && !container.has_name("body") && !container.has_name("html"))
                .then(|| (container, container.text().chars().count()))
        }
    }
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

/// Clean `html` for API clients: scrub it (see [`scrub`]), drop `exclude_tags`
/// matches and, when `include_tags` is set, everything that does not match it.
/// Hostile input is bounded: pages over [`MAX_SHAPE_INPUT_BYTES`] or nested
/// deeper than [`MAX_SHAPE_DEPTH`], and `include_tags` output over
/// [`MAX_SHAPE_OUTPUT_BYTES`], give [`ShapeError::TooLarge`].
pub fn shape_html(html: &str, shape: &Shape) -> Result<String, ShapeError> {
    let (include, exclude) = matchers(&shape.include_tags, &shape.exclude_tags)?;
    if html.len() > MAX_SHAPE_INPUT_BYTES {
        return Err(ShapeError::TooLarge);
    }
    // The HTML parser is quadratic in depth, so reject hopeless nesting first.
    if nests_beyond(html, 16 * MAX_SHAPE_DEPTH) {
        return Err(ShapeError::TooLarge);
    }
    let doc = Document::from(html);
    if too_deep(&doc) {
        return Err(ShapeError::TooLarge);
    }
    for matcher in &exclude {
        doc.select_matcher(matcher).remove();
    }
    let doc = if include.is_empty() {
        doc
    } else {
        // Document-order walk; a matched node is emitted whole and not entered,
        // so nested matches are never emitted twice.
        let mut body = String::new();
        let mut stack = vec![doc.root()];
        while let Some(node) = stack.pop() {
            if include.iter().any(|m| node.is_match(m)) {
                body.push_str(&node.html());
                if body.len() > MAX_SHAPE_OUTPUT_BYTES {
                    return Err(ShapeError::TooLarge);
                }
            } else {
                stack.extend(node.children_it(true));
            }
        }
        Document::from(format!("<html><body>{body}</body></html>"))
    };
    scrub(&doc, None, shape.remove_base64_images);
    Ok(doc.html().to_string())
}

/// Parse the include and exclude selectors once each, enforcing the caps.
/// The first selector that is invalid, too long or over the count is reported.
fn matchers(
    include: &[String],
    exclude: &[String],
) -> Result<(Vec<Matcher>, Vec<Matcher>), ShapeError> {
    let mut all = include
        .iter()
        .chain(exclude)
        .enumerate()
        .map(|(i, tag)| {
            if i >= MAX_SELECTORS || tag.len() > MAX_SELECTOR_BYTES {
                return Err(ShapeError::BadSelector(tag.clone()));
            }
            Matcher::new(tag).map_err(|_| ShapeError::BadSelector(tag.clone()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let exclude = all.split_off(include.len());
    Ok((all, exclude))
}

/// Elements that never add nesting: void, or closed implicitly by the parser.
const FLAT: [&str; 29] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr", "p", "li", "dt", "dd", "tr", "td", "th", "tbody", "thead", "tfoot", "option",
    "optgroup", "colgroup", "rt", "rp",
];

/// Linear-time estimate of whether `html` nests tags deeper than `limit`, from
/// tag text alone, without building a tree. Script and style bodies are skipped.
/// shortcut: counts unclosed non-void tags as open, so it can over-count on
/// malformed markup; the limit leaves slack and the parsed tree is checked exactly.
fn nests_beyond(html: &str, limit: usize) -> bool {
    let b = html.as_bytes();
    let (mut depth, mut i, mut foreign) = (0usize, 0usize, 0usize);
    while let Some(at) = b[i..].iter().position(|&c| c == b'<') {
        i += at;
        if b[i..].starts_with(b"<!--") {
            // Comments are not elements; an unclosed comment swallows the rest.
            match find_bytes(&b[i + 4..], b"-->") {
                Some(end) => {
                    i += 4 + end + 3;
                    continue;
                }
                None => return false,
            }
        }
        let mut start = i + 1;
        let closing = b.get(start) == Some(&b'/');
        start += usize::from(closing);
        let len = b[start..]
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b':'))
            .count();
        let name = &b[start..start + len];
        let after = start + len;
        if name.is_empty() {
            i = (i + 1).max(after);
            continue;
        }
        // Find the tag's closing `>`, skipping quoted attribute values and stopping at a
        // new `<` (a malformed tag is not a container).
        let mut k = after;
        let mut quote = None;
        while k < b.len() {
            let c = b[k];
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
            } else if c == b'"' || c == b'\'' {
                quote = Some(c);
            } else if c == b'>' || c == b'<' {
                break;
            }
            k += 1;
        }
        let ends_with_gt = k < b.len() && b[k] == b'>';
        let self_closing = ends_with_gt && !closing && foreign > 0 && k > after && b[k - 1] == b'/';
        i = k + usize::from(ends_with_gt);
        if !closing && (name.eq_ignore_ascii_case(b"script") || name.eq_ignore_ascii_case(b"style"))
        {
            // Only the matching closer: searching for both rescans to the end of the
            // input for the missing one on every opener (quadratic).
            let closer: &[u8] = if name.eq_ignore_ascii_case(b"script") {
                b"</script"
            } else {
                b"</style"
            };
            match find_bytes(&b[i..], closer) {
                Some(end) => {
                    i += end + closer.len();
                    while i < b.len() && b[i] != b'>' && b[i] != b'<' {
                        i += 1;
                    }
                    i += usize::from(i < b.len() && b[i] == b'>');
                    continue;
                }
                None => return false,
            }
        }
        if FLAT.iter().any(|t| name.eq_ignore_ascii_case(t.as_bytes())) {
            continue;
        }
        if closing {
            depth = depth.saturating_sub(1);
            if name.eq_ignore_ascii_case(b"svg") || name.eq_ignore_ascii_case(b"math") {
                foreign = foreign.saturating_sub(1);
            }
        } else {
            if name.eq_ignore_ascii_case(b"svg") || name.eq_ignore_ascii_case(b"math") {
                foreign += 1;
            }
            if !self_closing {
                depth += 1;
                if depth > limit {
                    return true;
                }
            }
        }
    }
    false
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

/// Whether the tree nests deeper than [`MAX_SHAPE_DEPTH`]; iterative, so hostile
/// nesting cannot overflow the stack.
fn too_deep(doc: &Document) -> bool {
    let mut stack = vec![(doc.root(), 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if depth > MAX_SHAPE_DEPTH {
            return true;
        }
        stack.extend(node.children_it(false).map(|child| (child, depth + 1)));
    }
    false
}

/// Replace `<math>` elements with a plain text `<span>` holding their `alttext` or TeX
/// annotation (HTML-escaped), so formulas survive [`DROP`] without keeping untrusted MathML.
fn preserve_math(doc: &Document) {
    let nodes: Vec<_> = doc.select("math").nodes().to_vec();
    for node in nodes {
        let sel = dom_query::Selection::from(node);
        let raw = node
            .attr("alttext")
            .map(|v| v.to_string())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let tex = sel.select(r#"annotation[encoding="application/x-tex"]"#);
                let t = tex.text().to_string();
                (!t.trim().is_empty()).then_some(t)
            });
        if let Some(raw) = raw {
            let escaped = raw
                .trim()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&#39;");
            sel.replace_with_html(format!("<span>{escaped}</span>"));
        }
    }
}

/// The one scrub for untrusted pages, used by [`sanitize`] and [`shape_html`].
/// Removes [`DROP`] elements, every `on*` attribute and [`STRIP_ATTRS`], and any
/// [`URL_ATTRS`] value that, ignoring case, whitespace and control characters
/// anywhere in it, starts with `javascript:`, `vbscript:` or `data:`. The one
/// exception is an `<img src>` holding a png, jpeg, gif or webp data URL while
/// `remove_base64_images` is false. With a `base`, `href` and `src` are also
/// resolved against it and anything but http(s) and mailto is dropped.
fn scrub(doc: &Document, base: Option<&Url>, remove_base64_images: bool) {
    preserve_math(doc);
    doc.select(DROP).remove();
    for node in doc.select("*").nodes() {
        let is_img = node
            .node_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("img"));
        for attr in node.attrs() {
            let name: &str = &attr.name.local;
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("on") || STRIP_ATTRS.contains(&lower.as_str()) {
                node.remove_attr(name);
            } else if URL_ATTRS.contains(&lower.as_str()) {
                // Only the scheme matters; bound the work on huge data URLs.
                let head: String = attr
                    .value
                    .chars()
                    .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
                    .take(24)
                    .collect::<String>()
                    .to_ascii_lowercase();
                if is_img && lower == "src" && !remove_base64_images && is_inline_image(&head) {
                    continue;
                }
                if ["javascript:", "vbscript:", "data:"]
                    .iter()
                    .any(|scheme| head.starts_with(scheme))
                {
                    node.remove_attr(name);
                } else if let (Some(base), "href" | "src") = (base, lower.as_str()) {
                    match safe_url(&attr.value, base) {
                        Some(url) => node.set_attr(name, &url),
                        None => node.remove_attr(name),
                    }
                }
            }
        }
    }
}

/// Whether a cleaned, lowercase URL head is a png, jpeg, gif or webp data URL.
fn is_inline_image(head: &str) -> bool {
    head.strip_prefix("data:image/").is_some_and(|rest| {
        ["png", "jpeg", "gif", "webp"].iter().any(|kind| {
            rest.strip_prefix(kind)
                .is_some_and(|tail| tail.starts_with([';', ',']))
        })
    })
}

/// Shape `html` and extract it: main content when asked, the whole body
/// otherwise. `html` of the result is always the cleaned HTML.
pub fn shaped_extract(html: &str, base: &Url, shape: &Shape) -> Result<ShapedPage, ShapeError> {
    // shape_html enforces the size and depth caps, so Readability, which is
    // quadratic in depth, only ever sees bounded input.
    let shaped = shape_html(html, shape)?;
    if shape.only_main_content {
        let (extracted, html) = extract_article(&shaped, base, shape.remove_base64_images);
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
            && signals.feeds.len() < MAX_FEEDS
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

/// Scrub active content and unsafe URLs, absolutize links.
fn sanitize(content: &str, base: &Url, remove_base64_images: bool) -> String {
    let doc = Document::from(content);
    scrub(&doc, Some(base), remove_base64_images);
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
pub fn strip_markdown(md: &str) -> String {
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
                    let mut depth = 1usize;
                    let mut in_quote = false;
                    while j < chars.len() && depth > 0 {
                        match chars[j] {
                            '\\' => j += 2,
                            '"' => {
                                in_quote = !in_quote;
                                j += 1;
                            }
                            '(' if !in_quote => {
                                depth += 1;
                                j += 1;
                            }
                            ')' if !in_quote => {
                                depth -= 1;
                                j += 1;
                            }
                            _ => j += 1,
                        }
                    }
                    if depth == 0 {
                        i = j;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nesting_scan_is_linear_on_script_openers_without_a_style_closer() {
        let html = "<script></script>".repeat(40_000);
        let t = std::time::Instant::now();
        assert!(!nests_beyond(&html, 100));
        assert!(t.elapsed().as_secs() < 2, "took {:?}", t.elapsed());
    }

    #[test]
    fn a_script_body_ends_at_its_own_closer() {
        // "</style" inside a script is text; the nesting after the script still counts.
        let html = format!("<script>x</style></script>{}", "<div>".repeat(300));
        assert!(nests_beyond(&html, 100));
    }

    #[test]
    fn nesting_scan_ignores_comments_attributes_and_non_foreign_slash() {
        // A comment or attribute mentioning a script opener must not hide nesting.
        let hidden = format!(
            "<!--<script>--><div data-x=\"<script>\">{}",
            "<div>".repeat(300)
        );
        assert!(nests_beyond(&hidden, 100));
        // `<div/>` is not self-closing in HTML.
        assert!(nests_beyond(&"<div/>".repeat(300), 100));
        // It is inside foreign content.
        assert!(!nests_beyond(
            &format!("<svg>{}</svg>", "<path/>".repeat(300)),
            100
        ));
    }

    #[test]
    fn feed_links_are_capped_per_page() {
        let base = Url::parse("https://example.com/").unwrap();
        let links: String = (0..200)
            .map(|i| {
                format!(r#"<link rel="alternate" type="application/rss+xml" href="/f{i}.xml">"#)
            })
            .collect();
        let signals = page_signals(
            &format!("<html><head>{links}</head><body></body></html>"),
            &base,
        );
        assert_eq!(signals.feeds.len(), MAX_FEEDS);
    }

    #[test]
    fn main_container_fallback_recovers_sections_after_dominant_dl() {
        let options: String = (0..15)
            .map(|i| {
                format!(
                    "<dt>--option-{i}</dt><dd><p>Option {i} controls one part of the commit \
                     operation, adding a useful behavior, changing how files are staged, and \
                     adjusting the resulting commit in a predictable way.</p></dd>"
                )
            })
            .collect();
        let extra: String = (1..=3)
            .map(|section| {
                let text = (1..=13)
                    .map(|word| {
                        format!(
                            "documentation paragraph {section} word {word} explains the behavior \
                             of this command and how its configuration affects the repository and \
                             its history over time"
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                format!(
                    r#"<div class="sect1"><h2>SECTION {section}</h2><div class="sectionbody"><p>{text}.</p></div></div>"#
                )
            })
            .collect();
        let html = format!(
            r#"<!DOCTYPE html><html><head><title>git-commit documentation</title></head><body>
            <div id="main">
              <div class="sect1"><h2>NAME</h2><div class="sectionbody"><p>git-commit - Record changes to the repository</p></div></div>
              <div class="sect1"><h2>SYNOPSIS</h2><div class="sectionbody"><pre>git commit [-a | --interactive] [-m &lt;msg&gt;]</pre></div></div>
              <div class="sect1"><h2>DESCRIPTION</h2><div class="sectionbody"><p>Create a new commit containing the current contents of the index and the given log message describing the changes.</p></div></div>
              <div class="sect1"><h2>OPTIONS</h2><div class="sectionbody"><div class="dlist"><dl>{options}</dl></div></div></div>
              {extra}
              <div class="sect1"><h2>FILES</h2><div class="sectionbody"><p>.git/COMMIT_EDITMSG</p></div></div>
            </div></body></html>"#
        );
        let base = Url::parse("https://example.com/").unwrap();
        let readability = Readability::new(html.as_str(), Some(base.as_str()), None)
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            !readability.text_content.contains("NAME"),
            "test must reproduce Readability keeping only the options block"
        );

        let e = extract(&html, &base);
        for needle in [
            "NAME",
            "git-commit - Record changes to the repository",
            "SYNOPSIS",
            "DESCRIPTION",
            "Create a new commit containing",
            "SECTION 3",
            "FILES",
        ] {
            assert!(e.text.contains(needle), "missing {needle}: {}", e.text);
        }
    }

    #[test]
    fn home_page_fallback_keeps_headline_links() {
        let lead: String = (1..=4)
            .map(|i| {
                format!(
                    "<p>Lead paragraph {i} describes the main story of the day with enough ordinary \
                     prose, commas, and detail to score as a real article paragraph on its own.</p>"
                )
            })
            .collect();
        let links: String = (1..=24)
            .map(|i| {
                format!(
                    r#"<li><a href="/stories/{i}">Headline number {i} about an interesting science discovery from this week</a></li>"#
                )
            })
            .collect();
        let html = format!(
            r#"<!DOCTYPE html><html><head><title>Daily Science News</title></head><body>
            <header><nav><a href="/">Home</a> <a href="/science">Science</a></nav></header>
            <main>
              <section class="lead"><h1><a href="/lead">Astronomers find unexpected water in a distant cloud</a></h1>{lead}</section>
              <section class="headlines"><h2>Latest headlines</h2><ul>{links}</ul>
                <a href="javascript:alert(2)">bad link</a><script>alert(1)</script>
              </section>
            </main>
            <footer><p>Copyright Daily Science News</p></footer></body></html>"#
        );
        let base = Url::parse("https://example.com/").unwrap();
        let readability = Readability::new(html.as_str(), Some(base.as_str()), None)
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            !readability.text_content.contains("Headline number 24"),
            "test must reproduce Readability dropping the headline list"
        );

        let e = extract(&html, &base);
        assert!(e.text.contains("Astronomers find unexpected water"));
        assert!(e.text.contains("Headline number 1 about"));
        assert!(e.text.contains("Headline number 24 about"));
        assert!(e.markdown.contains("https://example.com/stories/24"));
        assert!(!e.markdown.contains("javascript:"));
        assert!(!e.text.contains("alert(1)"));
    }

    #[test]
    fn multiple_articles_fallback_uses_common_container() {
        let lead: String = (1..=4)
            .map(|i| {
                format!(
                    "<p>Lead paragraph {i} describes the main story of the day with enough ordinary \
                     prose, commas, and detail to score as a real article paragraph on its own.</p>"
                )
            })
            .collect();
        let cards: String = (1..=15)
            .map(|i| {
                format!(
                    r#"<a href="/posts/{i}" class="cardlink"><article><h2>Headline number {i} about a recent event</h2><p>Short teaser for post {i} with a sentence of context.</p></article></a>"#
                )
            })
            .collect();
        let html = format!(
            r#"<!DOCTYPE html><html><head><title>Blog</title></head><body>
            <header><nav><a href="/">Home</a> <a href="/archive">Archive</a></nav></header>
            <div class="stream"><article class="lead"><h2><a href="/lead">A longer featured story headline</a></h2>{lead}</article>{cards}</div>
            <footer><p>Copyright Example Blog</p></footer></body></html>"#
        );
        let base = Url::parse("https://example.com/").unwrap();
        let readability = Readability::new(html.as_str(), Some(base.as_str()), None)
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            !readability.text_content.contains("Headline number 15"),
            "test must reproduce Readability dropping the other article cards"
        );

        let e = extract(&html, &base);
        assert!(e.text.contains("A longer featured story headline"));
        assert!(e.text.contains("Headline number 15 about"));
        assert!(e.markdown.contains("https://example.com/posts/15"));
    }

    #[test]
    fn normal_article_keeps_exact_readability_output() {
        let html = r#"<!DOCTYPE html><html><head><title>A normal article</title></head><body>
        <main>
          <article>
            <h1>A normal article title</h1>
            <p>A normal article has several paragraphs of continuous prose, with commas, clauses, and detail, so Readability keeps all of them as the main content of the page.</p>
            <p>The second paragraph adds more context and examples, making the article long enough that the extracted text comfortably covers most of the marked main container.</p>
            <p>The final paragraph closes the story with a short summary of what the reader should take away from the piece and why it matters.</p>
          </article>
          <aside><h2>Related reading</h2><a href="/other">Another story</a></aside>
        </main></body></html>"#;
        let base = Url::parse("https://example.com/").unwrap();
        let readability = Readability::new(html, Some(base.as_str()), None)
            .unwrap()
            .parse()
            .unwrap();
        let expected = to_markdown(&sanitize(&readability.content, &base, true));
        let e = extract(html, &base);
        assert_eq!(e.markdown, expected);
        assert!(e.text.contains("A normal article title"));
        assert!(!e.text.contains("Related reading"));
    }

    #[test]
    fn page_without_marked_container_keeps_readability_result() {
        let links: String = (1..=24)
            .map(|i| {
                format!(
                    r#"<li><a href="/stories/{i}">Headline number {i} about an interesting science discovery from this week</a></li>"#
                )
            })
            .collect();
        let html = format!(
            r#"<!DOCTYPE html><html><head><title>Plain page</title></head><body>
            <header><nav><a href="/">Home</a> <a href="/science">Science</a></nav></header>
            <h1>Plain page headline</h1>
            <p>Lead paragraph describing the main story with enough ordinary prose to be kept by Readability.</p>
            <ul>{links}</ul>
            <footer><p>Copyright Example</p></footer></body></html>"#
        );
        let base = Url::parse("https://example.com/").unwrap();
        let readability = Readability::new(html.as_str(), Some(base.as_str()), None)
            .unwrap()
            .parse()
            .unwrap();
        assert!(!readability.text_content.trim().is_empty());
        let expected = to_markdown(&sanitize(&readability.content, &base, true));
        let e = extract(&html, &base);
        assert_eq!(e.markdown, expected);
    }
}
