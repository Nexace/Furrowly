//! Safe Markdown to HTML for untrusted page content shown in a browser page or app web view.

use pulldown_cmark::{
    Alignment, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd, html::push_html,
};
use pulldown_cmark_escape::escape_href;

pub const MAX_RENDER_INPUT: usize = 2 * 1024 * 1024;
/// Output budget before the truncation notice; escaping can expand input several times over.
const MAX_RENDER_OUTPUT: usize = 2560 * 1024;
/// Containers nested deeper than this are dropped, which keeps output small and tags balanced.
const MAX_DEPTH: usize = 32;
const TRUNCATED: &str = "<p><em>Truncated.</em></p>\n";

fn safe_href(dest: &str, kind: LinkType) -> Option<String> {
    let url = if kind == LinkType::Email {
        format!("mailto:{dest}")
    } else {
        dest.to_string()
    };
    let lower = url.get(..8).unwrap_or(&url).to_ascii_lowercase();
    let scheme_ok = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:");
    (scheme_ok && !url.chars().any(|c| c.is_control() || c.is_whitespace())).then_some(url)
}

/// Render untrusted Markdown to HTML that is safe to embed: raw HTML is escaped, images become
/// alt text, only http, https and mailto links survive, and size and nesting are capped.
pub fn markdown_to_safe_html(md: &str) -> String {
    markdown_to_safe_html_with(md, &|_| true)
}

/// [`markdown_to_safe_html`] where a link is also dropped to its text unless `allow` accepts
/// its address. `allow` sees only http, https and mailto addresses, never anything else.
pub fn markdown_to_safe_html_with(md: &str, allow: &dyn Fn(&str) -> bool) -> String {
    let mut cut = md.len().min(MAX_RENDER_INPUT);
    while !md.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut truncated = cut < md.len();
    let mut out = String::new();
    let mut block: Vec<Event> = Vec::new();
    let (mut depth, mut skipped) = (0usize, 0usize);
    // One entry per open link: whether we emitted an <a> for it.
    let mut links: Vec<bool> = Vec::new();
    for ev in Parser::new_ext(
        &md[..cut],
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
    ) {
        // `depth` follows the parser's own nesting so a top-level block is known to be complete.
        let top_level_done = match &ev {
            Event::Start(_) => {
                depth += 1;
                false
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                depth == 0
            }
            _ => depth == 0,
        };
        match ev {
            Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => {}
            _ if skipped > 0 => match ev {
                Event::Start(_) => skipped += 1,
                Event::End(_) => skipped -= 1,
                _ => {}
            },
            Event::Start(_) if depth > MAX_DEPTH => skipped += 1,
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                // Never nest an <a>: an inner link keeps only its text.
                let url = if links.contains(&true) {
                    None
                } else {
                    safe_href(&dest_url, link_type).filter(|url| allow(url))
                };
                links.push(url.is_some());
                if let Some(url) = url {
                    let mut h = String::from("<a href=\"");
                    let _ = escape_href(&mut h, &url);
                    h.push_str("\" rel=\"noopener noreferrer nofollow\">");
                    block.push(Event::Html(CowStr::from(h)));
                }
            }
            Event::End(TagEnd::Link) => {
                if links.pop() == Some(true) {
                    block.push(Event::Html(CowStr::from("</a>")));
                }
            }
            // Cell alignment would render an inline style attribute, which a strict CSP blocks.
            Event::Start(Tag::Table(al)) => {
                block.push(Event::Start(Tag::Table(vec![Alignment::None; al.len()])))
            }
            Event::Html(t) | Event::InlineHtml(t) => block.push(Event::Text(t)),
            ev => block.push(ev),
        }
        if top_level_done && !block.is_empty() {
            let mut chunk = String::new();
            push_html(&mut chunk, block.drain(..));
            if out.len() + chunk.len() > MAX_RENDER_OUTPUT {
                truncated = true;
                break;
            }
            out.push_str(&chunk);
        }
    }
    if truncated {
        out.push_str(TRUNCATED);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_active(h: &str) {
        let l = h.to_ascii_lowercase();
        for bad in [
            "<script",
            "<img",
            "<iframe",
            "<svg",
            "<b ",
            "<a href=\"java",
            "href=\"data",
            "href=\"file",
            "href=\"vbs",
            "onerror=\"",
            " onclick",
        ] {
            assert!(!l.contains(bad), "{bad} in {h}");
        }
    }

    #[test]
    fn raw_html_is_escaped() {
        let h = markdown_to_safe_html("<script>alert(1)</script>\n\n<b onclick=x>hi</b>");
        assert!(!h.contains("<script"));
        assert!(!h.contains("<b "));
        assert!(h.contains("&lt;script&gt;"));
    }

    #[test]
    fn javascript_links_dropped() {
        let h = markdown_to_safe_html("[x](javascript:alert(1))");
        assert!(!h.contains("href"));
        assert!(h.contains("x"));
    }

    #[test]
    fn data_file_and_relative_links_dropped() {
        for u in [
            "data:text/html,x",
            "file:///etc/passwd",
            "/relative",
            "vbscript:x",
        ] {
            let h = markdown_to_safe_html(&format!("[x]({u})"));
            assert!(!h.contains("href"), "{u}: {h}");
            assert!(h.contains('x'));
        }
    }

    #[test]
    fn http_links_get_safe_rel() {
        assert!(
            markdown_to_safe_html("[a](https://a.com/)")
                .contains(r#"<a href="https://a.com/" rel="noopener noreferrer nofollow">"#)
        );
    }

    #[test]
    fn mailto_allowed() {
        let h = markdown_to_safe_html("[m](mailto:a@b.com) <c@d.org>");
        assert!(
            h.contains(r#"<a href="mailto:a@b.com" rel="noopener noreferrer nofollow">m</a>"#),
            "{h}"
        );
        assert!(h.contains(r#"href="mailto:c@d.org""#), "{h}");
    }

    #[test]
    fn images_become_alt_text() {
        let h = markdown_to_safe_html("![a cat](https://x/y.png)");
        assert!(!h.contains("<img"));
        assert!(h.contains("a cat"));
    }

    #[test]
    fn attribute_injection_escaped() {
        let h = markdown_to_safe_html(r#"[x](<https://a.com/"onmouseover="alert(1)>)"#);
        assert!(!h.contains(r#"" onmouseover"#));
        assert!(!h.contains(r#""onmouseover"#));
    }

    #[test]
    fn tables_code_and_lists_render() {
        let h = markdown_to_safe_html(
            "|a|b|\n|-|-|\n|1|2|\n\n```rust\nlet x = 1 < 2;\n```\n\n- one\n- ~~two~~\n",
        );
        assert!(h.contains("<table>"), "{h}");
        assert!(h.contains("<pre><code"), "{h}");
        assert!(h.contains("&lt; 2"), "{h}");
        assert!(h.contains("<ul>"), "{h}");
        assert!(h.contains("<del>two</del>"), "{h}");
    }

    #[test]
    fn output_capped() {
        let h = markdown_to_safe_html(&"word ".repeat(1_000_000));
        assert!(h.len() < 3 * 1024 * 1024);
        assert!(h.ends_with("<p><em>Truncated.</em></p>\n"));
    }

    #[test]
    fn small_input_not_marked_truncated() {
        assert!(!markdown_to_safe_html("hello").contains("Truncated"));
    }

    #[test]
    fn inline_img_onerror_escaped() {
        let h = markdown_to_safe_html(
            "a <img src=x onerror=alert(1)> b\n\n<img src=x onerror=alert(1)>",
        );
        no_active(&h);
        assert!(h.contains("&lt;img"), "{h}");
    }

    #[test]
    fn obfuscated_schemes_dropped() {
        for md in [
            "[x](  javascript:alert(1))",
            "[x](JaVaScRiPt:alert(1))",
            "[x](\u{1}javascript:alert(1))",
            "[x](java&#115;cript:alert(1))",
            "[x](java&#x73;cript:alert(1))",
            "[x](&#106;avascript:alert(1))",
            "[x](java\tscript:alert(1))",
            "[x](<javascript:alert(1)>)",
            "[x](\\javascript:alert(1))",
            "[x]( \u{0}https://a.com)",
            "<javascript:alert(1)>",
            "<vbscript:x>",
            "[x][r]\n\n[r]: javascript:alert(1)",
            "[x][r]\n\n[r]: data:text/html;base64,AAAA \"t\"",
            "[r]\n\n[r]: JAVASCRIPT:alert(1)",
        ] {
            let h = markdown_to_safe_html(md);
            assert!(!h.contains("href"), "{md:?} -> {h}");
            assert!(!h.to_ascii_lowercase().contains("<a"), "{md:?} -> {h}");
        }
    }

    #[test]
    fn link_title_quotes_do_not_break_out() {
        let h = markdown_to_safe_html(r#"[x](https://a.com/ "t\" onmouseover=\"alert(1)")"#);
        assert!(!h.contains("onmouseover=\""), "{h}");
        assert!(!h.contains(" onmouseover"), "{h}");
        let h = markdown_to_safe_html("[x](https://a.com/?q=1&r='\"<>)");
        assert!(!h.contains("<>"), "{h}");
        assert!(h.contains("&amp;r="), "{h}");
        assert!(!h.contains("&amp;amp;"), "{h}");
        assert_eq!(h.matches('"').count(), 4, "{h}");
    }

    #[test]
    fn html_in_tables_and_headings_escaped() {
        let h = markdown_to_safe_html(
            "# <img src=x onerror=alert(1)>\n\n|<script>a</script>|b|\n|-|-|\n|<svg onload=x>|[l](javascript:x)|\n",
        );
        no_active(&h);
        assert!(h.contains("<h1>"));
        assert!(h.contains("<th>"));
        assert!(h.contains("<td>"));
    }

    fn balanced(h: &str) {
        for t in [
            "blockquote",
            "ul",
            "ol",
            "li",
            "p",
            "table",
            "pre",
            "em",
            "strong",
        ] {
            assert_eq!(
                h.matches(&format!("<{t}>")).count(),
                h.matches(&format!("</{t}>")).count(),
                "{t}"
            );
        }
        assert_eq!(
            h.matches("<a ").count(),
            h.matches("</a>").count(),
            "a: {h}"
        );
    }

    #[test]
    fn nested_links_stay_balanced() {
        let h =
            markdown_to_safe_html("[a <javascript:x> b](https://evil.example/)\n\nnext block text");
        balanced(&h);
        assert_eq!(h.matches("<a ").count(), 1, "{h}");
        assert!(h.contains("</a></p>"), "{h}");
        assert!(h.contains("<p>next block text</p>"), "{h}");

        let h = markdown_to_safe_html("[a <https://x> b](https://c)");
        balanced(&h);
        assert_eq!(h.matches("<a ").count(), 1, "{h}");
        assert!(h.contains("https://x"), "{h}");

        let h = markdown_to_safe_html("[a <https://x> b](javascript:x)");
        balanced(&h);
        assert_eq!(h.matches("<a ").count(), 1, "{h}");
        assert!(!h.contains("javascript"), "{h}");

        let h = markdown_to_safe_html(
            "[![alt [in](https://i.example) text](https://i.png)](https://o.example)\n\nafter",
        );
        balanced(&h);
        assert_eq!(h.matches("<a ").count(), 1, "{h}");
        assert!(h.contains("alt") && h.contains("<p>after</p>"), "{h}");

        let h = markdown_to_safe_html(
            "[![alt <https://i.example> t](https://i.png)](https://o.example)\n\nafter",
        );
        balanced(&h);
        assert_eq!(h.matches("<a ").count(), 1, "{h}");
        assert!(h.contains("<p>after</p>"), "{h}");
    }

    #[test]
    fn table_alignment_emits_no_inline_style() {
        let h = markdown_to_safe_html("|a|b|c|\n|:-|:-:|-:|\n|1|2|3|\n");
        assert!(h.contains("<table>") && h.contains("<td>3</td>"), "{h}");
        assert!(!h.contains("style"), "{h}");
    }

    #[test]
    fn deep_nesting_capped() {
        let q = format!("{} x\n", ">".repeat(5000));
        let h = markdown_to_safe_html(&q);
        balanced(&h);
        assert!(h.len() < 100_000, "{}", h.len());
        assert!(h.matches("<blockquote>").count() <= MAX_DEPTH, "{h}");
        let l: String = (0..5000)
            .map(|i| format!("{}- x\n", " ".repeat(i.min(60) * 2)))
            .collect();
        let h = markdown_to_safe_html(&l);
        balanced(&h);
        assert!(h.len() < 1_000_000);
        let q = format!("{}x\n", "> ".repeat(5000));
        balanced(&markdown_to_safe_html(&q));
        let e = format!("{}x{}", "*a ".repeat(5000), "*".repeat(5000));
        balanced(&markdown_to_safe_html(&e));
    }

    #[test]
    fn escape_expansion_capped_and_balanced() {
        let h = markdown_to_safe_html(&"<&>\n\n".repeat(600_000));
        assert!(h.len() < 3 * 1024 * 1024, "{}", h.len());
        assert!(h.ends_with("<p><em>Truncated.</em></p>\n"));
        balanced(&h);
        let h = markdown_to_safe_html(&"<".repeat(MAX_RENDER_INPUT));
        assert!(h.len() < 3 * 1024 * 1024);
        assert!(h.ends_with("<p><em>Truncated.</em></p>\n"));
    }

    #[test]
    fn huge_input_and_char_boundary() {
        let t = std::time::Instant::now();
        let h = markdown_to_safe_html(&"é\n\n".repeat(7_000_000));
        assert!(h.len() < 3 * 1024 * 1024);
        assert!(h.ends_with("<p><em>Truncated.</em></p>\n"));
        let h = markdown_to_safe_html(&format!("{}é", "a".repeat(MAX_RENDER_INPUT - 1)));
        assert!(h.ends_with("<p><em>Truncated.</em></p>\n"));
        assert!(t.elapsed().as_secs() < 20);
    }

    #[test]
    fn pathological_inline_input_does_not_hang() {
        let t = std::time::Instant::now();
        for s in [
            "[".repeat(100_000),
            "*a".repeat(100_000),
            "[a](".repeat(50_000),
            "`".repeat(100_000),
            "![".repeat(50_000),
        ] {
            let _ = markdown_to_safe_html(&s);
        }
        assert!(t.elapsed().as_secs() < 20);
    }

    #[test]
    fn link_filter_keeps_text_and_never_sees_unsafe_schemes() {
        use std::cell::RefCell;
        let seen = RefCell::new(Vec::new());
        let allow = |url: &str| {
            seen.borrow_mut().push(url.to_owned());
            !url.contains("blocked.example")
        };
        let md = "[a](https://blocked.example/x) and [b](https://ok.example/) and \
                  [c](javascript:alert(1)) and <mailto:m@ok.example>";
        let h = markdown_to_safe_html_with(md, &allow);
        assert!(!h.contains("blocked.example"), "{h}");
        assert!(
            h.contains(r#"<a href="https://ok.example/" rel="noopener noreferrer nofollow">b</a>"#),
            "{h}"
        );
        assert!(h.contains("mailto:m@ok.example"), "{h}");
        assert!(
            h.contains("a and") && h.contains("c and"),
            "link text survives: {h}"
        );
        assert_eq!(h.matches("<a ").count(), h.matches("</a>").count());
        assert!(
            !seen.borrow().iter().any(|u| u.starts_with("javascript")),
            "{seen:?}"
        );
        // The default keeps every safe link.
        let h = markdown_to_safe_html(md);
        assert!(h.contains("https://blocked.example/x"), "{h}");
    }

    #[test]
    fn empty_and_weird_input_ok() {
        assert_eq!(markdown_to_safe_html(""), "");
        let _ = markdown_to_safe_html("\u{0}\u{feff}\r\n\r\n\u{202e}");
    }
}
