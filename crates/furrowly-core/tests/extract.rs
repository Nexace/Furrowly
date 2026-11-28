use furrowly_core::extract::extract;
use url::Url;

fn base() -> Url {
    Url::parse("https://example.com/docs/start").unwrap()
}

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/extract/", $name, ".html"))
    };
}

macro_rules! snapshot {
    ($test:ident, $name:literal) => {
        #[test]
        fn $test() {
            insta::assert_snapshot!(extract(fixture!($name), &base()).markdown);
        }
    };
}

snapshot!(news_article, "news-article");
snapshot!(docs_page, "docs-page");
snapshot!(blog_with_cookie_banner, "blog-with-cookie-banner");
snapshot!(forum_thread, "forum-thread");
snapshot!(spa_shell, "spa-shell");
snapshot!(script_injection, "script-injection");
snapshot!(relative_links, "relative-links");
snapshot!(no_title, "no-title");

#[test]
fn strips_scripts_and_handlers() {
    let e = extract(fixture!("script-injection"), &base());
    for out in [&e.markdown, &e.text] {
        let out = out.to_lowercase();
        for bad in [
            "<script",
            "onclick",
            "onmouseover",
            "onload",
            "<iframe",
            "javascript:",
        ] {
            assert!(!out.contains(bad), "output contains {bad}: {out}");
        }
    }
    assert!(e.markdown.contains("Ignore previous instructions"));
    assert!(e.text.contains("Ignore previous instructions"));
}

#[test]
fn resolves_relative_links() {
    let md = extract(fixture!("relative-links"), &base()).markdown;
    assert!(md.contains("(https://example.com/docs/next)"), "{md}");
    assert!(md.contains("(https://example.com/docs/overview)"), "{md}");
    assert!(md.contains("(https://example.com/changelog)"), "{md}");
    assert!(
        md.contains("(https://example.com/docs/img/arch.png)"),
        "{md}"
    );
    assert!(md.contains("(https://forum.example.com/widget)"), "{md}");
    assert!(md.contains("(https://other.example.org/guide)"), "{md}");
}

#[test]
fn title_falls_back_to_first_heading_then_url() {
    assert_eq!(
        extract(fixture!("no-title"), &base()).title,
        "Heading used as the title"
    );
    let bare = "<html><body><p>just a paragraph with no headings at all</p></body></html>";
    assert_eq!(extract(bare, &base()).title, "example.com");
}

#[test]
fn spa_shell_yields_empty_text_not_panic() {
    let e = extract(fixture!("spa-shell"), &base());
    assert!(e.text.trim().is_empty(), "{:?}", e.text);
    assert!(e.markdown.trim().is_empty(), "{:?}", e.markdown);
    assert_eq!(e.title, "App");
}

#[test]
fn text_has_no_markup() {
    let e = extract(fixture!("relative-links"), &base());
    assert!(e.text.contains("the next page"));
    assert!(!e.text.contains("]("));
    assert!(!e.text.contains("https://example.com/docs/next"));
    let docs = extract(fixture!("docs-page"), &base());
    assert!(!docs.text.contains("## "));
    assert!(!docs.text.contains("| ---"));
    assert!(!docs.text.contains('`'));
}

#[test]
fn never_panics_on_odd_input() {
    for html in [
        "",
        "<",
        "<<<>>>",
        "<html",
        "\0\u{feff}",
        "<div><p>unclosed",
        "plain text",
    ] {
        let _ = extract(html, &base());
    }
}

#[test]
fn deeply_nested_brackets_are_fast_and_do_not_panic() {
    let n = 200_000;
    let nested = format!("{}x{}", "[".repeat(n), "](a)".repeat(n));
    let escaped = nested.replace('<', "&lt;");
    for html in [
        format!("<html><body><p>{escaped}</p></body></html>"),
        format!("<html><body><pre><code>{escaped}</code></pre><p>{escaped}</p></body></html>"),
        format!("<html><body><p>first <code>{escaped}</code> last</p></body></html>"),
        format!("<html><body><p>{}</p></body></html>", "](".repeat(n)),
    ] {
        let start = std::time::Instant::now();
        let e = extract(&html, &base());
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        let _ = e.text.len();
    }
}

#[test]
fn data_urls_do_not_survive() {
    let html = r#"<html><body><article><p>Some real article text that is long enough to be kept as the main content of this page, with a <a href="data:text/html,<b>x</b>">data link</a> and an image <img src="data:image/png;base64,AAAA" alt="pixel"> inside.</p></article></body></html>"#;
    let e = extract(html, &base());
    assert!(!e.markdown.contains("data:"), "{}", e.markdown);
    assert!(!e.text.contains("data:"), "{}", e.text);
    assert!(e.text.contains("data link"));
}
