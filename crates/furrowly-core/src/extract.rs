//! HTML main-content extraction.
//!
//! Input is untrusted web content. Nothing in it is executed or interpreted as
//! instructions: scripts, event handlers, iframes and unsafe link schemes are
//! dropped, and text that merely reads like a prompt is kept as plain data.

use dom_query::Document;
use dom_smoothie::Readability;
use url::Url;

/// Main content of a page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extracted {
    pub title: String,
    pub markdown: String,
    pub text: String,
}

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

/// Replace `[label](url)` and `![alt](url)` by their label, drop emphasis and
/// code markers, and unescape backslash escapes.
fn strip_inline(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if chars.get(i + 1).is_some_and(char::is_ascii_punctuation) => {
                out.push(chars[i + 1]);
                i += 2;
            }
            '`' | '*' => i += 1,
            '~' if chars.get(i + 1) == Some(&'~') => i += 2,
            '_' if chars.get(i + 1) == Some(&'_') => i += 2,
            '!' if chars.get(i + 1) == Some(&'[') => i += 1,
            '[' => match link_end(&chars, i) {
                Some((label_end, dest_end)) => {
                    out.push_str(&strip_inline(
                        &chars[i + 1..label_end].iter().collect::<String>(),
                    ));
                    i = dest_end + 1;
                }
                None => {
                    out.push('[');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// For `[label](dest)` starting at `open`, the indices of `]` and the closing `)`.
fn link_end(chars: &[char], open: usize) -> Option<(usize, usize)> {
    let mut depth = 0;
    let mut i = open;
    let label_end = loop {
        match *chars.get(i)? {
            '\\' => i += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    break i;
                }
            }
            _ => {}
        }
        i += 1;
    };
    if chars.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let mut depth = 0;
    for (j, &c) in chars.iter().enumerate().skip(label_end + 1) {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((label_end, j));
                }
            }
            _ => {}
        }
    }
    None
}
