//! Outbound link extraction from Markdown.

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use url::Url;

use crate::urlnorm::canonicalize;

/// One link out of a Markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutLink {
    pub url: Url,
    pub anchor: String,
}

pub const MAX_LINKS_PER_DOC: usize = 100;
pub const MAX_ANCHOR_CHARS: usize = 100;

/// Links in `markdown` resolved against `base`, canonical, deduplicated in document order,
/// capped at [`MAX_LINKS_PER_DOC`]. Images, fragments, `base` itself and non-http links drop.
pub fn outbound_links(markdown: &str, base: &Url) -> Vec<OutLink> {
    let base = canonicalize(base.as_str()).unwrap_or_else(|_| base.clone());
    let mut links: Vec<OutLink> = Vec::new();
    let mut current: Option<(String, String)> = None;
    let mut image_depth = 0usize;

    for event in Parser::new(markdown) {
        match event {
            Event::Start(Tag::Image { .. }) => image_depth += 1,
            Event::End(TagEnd::Image) => image_depth = image_depth.saturating_sub(1),
            Event::Start(Tag::Link { dest_url, .. }) if image_depth == 0 => {
                current = Some((dest_url.into_string(), String::new()));
            }
            Event::End(TagEnd::Link) => {
                let Some((dest, anchor)) = current.take() else {
                    continue;
                };
                let Some(url) = base
                    .join(&dest)
                    .ok()
                    .and_then(|url| canonicalize(url.as_str()).ok())
                else {
                    continue;
                };
                if url == base || links.iter().any(|link| link.url == url) {
                    continue;
                }
                links.push(OutLink {
                    url,
                    anchor: tidy_anchor(&anchor),
                });
                if links.len() == MAX_LINKS_PER_DOC {
                    break;
                }
            }
            Event::Text(text) | Event::Code(text) if image_depth == 0 => {
                if let Some((_, anchor)) = current.as_mut() {
                    anchor.push_str(&text);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, anchor)) = current.as_mut() {
                    anchor.push(' ');
                }
            }
            _ => {}
        }
    }

    links
}

fn tidy_anchor(anchor: &str) -> String {
    anchor
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_ANCHOR_CHARS)
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://example.com/page").unwrap()
    }

    #[test]
    fn extracts_inline_links_with_anchor() {
        let links = outbound_links(
            "See [Rust](https://rust-lang.org/) and [*docs*](https://docs.rs/).",
            &base(),
        );
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].url.as_str(), "https://rust-lang.org/");
        assert_eq!(links[0].anchor, "Rust");
        assert_eq!(links[1].url.as_str(), "https://docs.rs/");
        assert_eq!(links[1].anchor, "docs");
    }

    #[test]
    fn resolves_relative_against_base() {
        let links = outbound_links(
            "[up](../c?utm_source=x) [root](/root) [proto](//other.example/p)",
            &Url::parse("https://example.com/a/b").unwrap(),
        );
        assert_eq!(
            links.iter().map(|l| l.url.as_str()).collect::<Vec<_>>(),
            [
                "https://example.com/c",
                "https://example.com/root",
                "https://other.example/p"
            ]
        );
    }

    #[test]
    fn drops_self_fragment_and_non_http() {
        let links = outbound_links(
            "[top](#top) [self](https://example.com/page) [frag](https://example.com/page#x) \
             [mail](mailto:a@example.com) [js](javascript:alert(1))",
            &base(),
        );
        assert!(links.is_empty(), "{links:?}");
    }

    #[test]
    fn dedupes_by_canonical_url_keeping_first_anchor() {
        let links = outbound_links(
            "[first](https://example.com/x?utm_source=a) [second](HTTPS://EXAMPLE.com:443/x)",
            &base(),
        );
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url.as_str(), "https://example.com/x");
        assert_eq!(links[0].anchor, "first");
    }

    #[test]
    fn ignores_images() {
        let links = outbound_links(
            "[![alt](https://img.example/i.png)](https://example.com/target) ![only](https://img.example/x.png)",
            &base(),
        );
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url.as_str(), "https://example.com/target");
        assert_eq!(links[0].anchor, "");
    }

    #[test]
    fn caps_at_100_links() {
        let markdown: String = (0..150)
            .map(|i| format!("[l{i}](https://example.com/{i}) "))
            .collect();
        let links = outbound_links(&markdown, &base());
        assert_eq!(links.len(), MAX_LINKS_PER_DOC);
        assert_eq!(links[99].url.as_str(), "https://example.com/99");
    }

    #[test]
    fn anchor_truncated_to_100_chars_and_whitespace_collapsed() {
        let long = "a".repeat(150);
        let markdown =
            format!("[word   spaced\ntext](https://example.com/a) [{long}](https://example.com/b)");
        let links = outbound_links(&markdown, &base());
        assert_eq!(links[0].anchor, "word spaced text");
        assert_eq!(links[1].anchor.len(), MAX_ANCHOR_CHARS);
        assert!(links[1].anchor.chars().all(|c| c == 'a'));
    }

    #[test]
    fn multibyte_anchor_truncated_by_chars_without_panic() {
        let long = "é".repeat(150);
        let links = outbound_links(&format!("[{long}](https://example.com/a)"), &base());
        assert_eq!(links[0].anchor.chars().count(), MAX_ANCHOR_CHARS);
    }
}
