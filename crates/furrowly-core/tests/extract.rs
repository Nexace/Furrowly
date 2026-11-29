use furrowly_core::extract::{MAX_LINKS_PER_PAGE, PageSignals, extract, page_signals};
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
        let _ = page_signals(html, &base());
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
fn links_resolved_canonical_deduped() {
    let signals = page_signals(fixture!("signals"), &base());
    let links: Vec<&str> = signals.links.iter().map(Url::as_str).collect();
    assert_eq!(
        links,
        [
            "https://example.com/docs/next",
            "https://example.com/docs/overview",
            "https://example.com/changelog",
            "https://other.example.org/guide",
        ]
    );
}

#[test]
fn skips_nofollow_and_non_http_links() {
    let signals = page_signals(fixture!("signals"), &base());
    let links: Vec<&str> = signals.links.iter().map(Url::as_str).collect();
    assert!(
        !links.iter().any(|link| {
            link.contains("/private")
                || link.starts_with("mailto:")
                || link.starts_with("javascript:")
        }),
        "{links:?}"
    );
}

#[test]
fn meta_robots_noindex_nofollow() {
    let signals = page_signals(fixture!("noindex"), &base());
    assert!(signals.noindex);
    assert!(signals.nofollow);
    assert!(signals.links.is_empty());
}

#[test]
fn canonical_and_feed_autodiscovery() {
    let signals = page_signals(fixture!("signals"), &base());
    assert_eq!(
        signals.canonical.as_ref().map(Url::as_str),
        Some("https://example.com/docs/start")
    );
    let feeds: Vec<&str> = signals.feeds.iter().map(Url::as_str).collect();
    assert_eq!(
        feeds,
        [
            "https://example.com/feed.xml",
            "https://example.com/atom.xml",
        ]
    );
}

#[test]
fn caps_links() {
    let html: String = (0..600)
        .map(|i| format!(r#"<a href="/p/{i}">{i}</a>"#))
        .collect();
    let signals = page_signals(&html, &base());
    assert_eq!(signals.links.len(), MAX_LINKS_PER_PAGE);
    assert_eq!(signals.links[0].as_str(), "https://example.com/p/0");
    assert_eq!(
        signals.links[MAX_LINKS_PER_PAGE - 1].as_str(),
        "https://example.com/p/499"
    );
}

#[test]
fn reads_html_lang() {
    let signals = page_signals(fixture!("meta"), &base());
    assert_eq!(signals.lang.as_deref(), Some("pt-br"));

    let html = r#"<html><head><meta http-equiv="content-language" content="EN_us"></head><body></body></html>"#;
    assert_eq!(page_signals(html, &base()).lang.as_deref(), Some("en-us"));
}

#[test]
fn published_from_article_meta_then_jsonld() {
    assert_eq!(
        page_signals(fixture!("meta"), &base()).published_at,
        Some(1_714_979_289)
    );

    let graph = r#"<html><head><script type="application/ld+json">{"@context":"https://schema.org","@graph":[{"@type":"Article","datePublished":"2023-04-05"}]}</script></head><body></body></html>"#;
    assert_eq!(
        page_signals(graph, &base()).published_at,
        Some(1_680_652_800)
    );

    let top = r#"<html><head><script type="application/ld+json">{"datePublished":"2023-04-05T00:00:00"}</script></head><body></body></html>"#;
    assert_eq!(page_signals(top, &base()).published_at, Some(1_680_652_800));
}

#[test]
fn date_only_and_future_dates() {
    let date = r#"<html><head><meta property="article:published_time" content="2026-03-01"></head><body></body></html>"#;
    assert_eq!(
        page_signals(date, &base()).published_at,
        Some(1_772_323_200)
    );

    let datetime = r#"<html><head><meta name="pubdate" content="2026-03-01T00:00:00"></head><body></body></html>"#;
    assert_eq!(
        page_signals(datetime, &base()).published_at,
        Some(1_772_323_200)
    );

    let itemprop =
        r#"<html><body><span itemprop="datePublished" content="2026-03-01"></span></body></html>"#;
    assert_eq!(
        page_signals(itemprop, &base()).published_at,
        Some(1_772_323_200)
    );

    let time =
        r#"<html><body><article><time datetime="2026-03-01">March</time></article></body></html>"#;
    assert_eq!(
        page_signals(time, &base()).published_at,
        Some(1_772_323_200)
    );

    let future = r#"<html><head><meta property="article:published_time" content="2999-01-01"></head><body></body></html>"#;
    assert_eq!(page_signals(future, &base()).published_at, None);
}

#[test]
fn description_capped_at_500() {
    let signals = page_signals(fixture!("meta"), &base());
    let description = signals.description.expect("description");
    assert_eq!(description.chars().count(), 500, "{description}");
    assert!(description.starts_with("Short description of the page."));
    assert!(!description.contains("  "), "{description}");

    let og = r#"<html><head><meta property="og:description" content=" from   og "></head><body></body></html>"#;
    assert_eq!(
        page_signals(og, &base()).description.as_deref(),
        Some("from og")
    );
}

#[test]
fn old_frames_without_fields_decode() {
    let old = r#"{"links":[],"noindex":true,"nofollow":false,"canonical":null,"feeds":[]}"#;
    let signals: PageSignals = serde_json::from_str(old).unwrap();
    assert!(signals.noindex);
    assert_eq!(signals.lang, None);
    assert_eq!(signals.published_at, None);
    assert_eq!(signals.description, None);
}

#[test]
fn data_urls_do_not_survive() {
    let html = r#"<html><body><article><p>Some real article text that is long enough to be kept as the main content of this page, with a <a href="data:text/html,<b>x</b>">data link</a> and an image <img src="data:image/png;base64,AAAA" alt="pixel"> inside.</p></article></body></html>"#;
    let e = extract(html, &base());
    assert!(!e.markdown.contains("data:"), "{}", e.markdown);
    assert!(!e.text.contains("data:"), "{}", e.text);
    assert!(e.text.contains("data link"));
}
