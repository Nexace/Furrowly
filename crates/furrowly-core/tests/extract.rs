use furrowly_core::extract::{
    MAX_LINKS_PER_PAGE, PageSignals, Shape, ShapeError, extract, page_signals, shape_html,
    shaped_extract,
};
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

#[test]
fn exclude_tags_removed() {
    let shape = Shape {
        only_main_content: false,
        exclude_tags: vec!["nav".into(), ".ads".into()],
        ..Shape::default()
    };
    let page = shaped_extract(fixture!("shaping"), &base(), &shape).unwrap();
    let md = page.extracted.markdown;
    assert!(!md.contains("Home navigation"), "{md}");
    assert!(!md.contains("sponsored product"), "{md}");
    assert!(md.contains("The article body"), "{md}");
}

#[test]
fn include_tags_keep_only_matches() {
    let shape = Shape {
        only_main_content: false,
        include_tags: vec!["article h2".into()],
        ..Shape::default()
    };
    let page = shaped_extract(fixture!("shaping"), &base(), &shape).unwrap();
    let md = page.extracted.markdown;
    assert!(md.contains("First section"), "{md}");
    assert!(md.contains("Second section"), "{md}");
    assert!(!md.contains("The article body"), "{md}");
    assert!(!md.contains("Sidebar subscription pitch"), "{md}");
}

#[test]
fn full_content_keeps_sidebar() {
    let full = Shape {
        only_main_content: false,
        ..Shape::default()
    };
    let full_md = shaped_extract(fixture!("shaping"), &base(), &full)
        .unwrap()
        .extracted
        .markdown;
    assert!(full_md.contains("Sidebar subscription pitch"), "{full_md}");

    let main_md = shaped_extract(fixture!("shaping"), &base(), &Shape::default())
        .unwrap()
        .extracted
        .markdown;
    assert!(!main_md.contains("Sidebar subscription pitch"), "{main_md}");
    assert!(main_md.contains("The article body"), "{main_md}");
}

#[test]
fn cleaned_html_has_no_scripts_or_handlers() {
    let html = shape_html(fixture!("shaping"), &Shape::default()).unwrap();
    let lower = html.to_lowercase();
    for bad in [
        "<script",
        "<style",
        "<noscript",
        "<template",
        "<iframe",
        "<object",
        "<embed",
        "onclick",
        "onload",
        "srcdoc=",
        "javascript:",
    ] {
        assert!(!lower.contains(bad), "cleaned html contains {bad}: {lower}");
    }
    assert!(lower.contains(r#"href="/safe""#), "{lower}");
}

#[test]
fn blocks_uppercase_handlers_and_obfuscated_javascript_urls() {
    let html = shape_html(fixture!("shaping"), &Shape::default()).unwrap();
    let lower = html.to_lowercase();
    assert!(!lower.contains("onclick"), "{lower}");
    assert!(!lower.contains("onload"), "{lower}");
    assert!(!lower.contains("javascript:"), "{lower}");
    assert!(!lower.contains("script:alert"), "{lower}");
    assert!(!lower.contains("srcdoc="), "{lower}");
    assert!(!lower.contains("xlink:href"), "{lower}");
    assert!(html.contains("JavaScript space link"), "{html}");
    assert!(html.contains("JavaScript tab link"), "{html}");
    assert!(html.contains("JavaScript upper link"), "{html}");
}

#[test]
fn base64_images_stripped() {
    let kept = shaped_extract(
        fixture!("shaping"),
        &base(),
        &Shape {
            only_main_content: false,
            remove_base64_images: false,
            ..Shape::default()
        },
    )
    .unwrap();
    assert!(kept.html.contains("data:image/gif"), "{}", kept.html);
    assert!(
        kept.extracted.markdown.contains("data:image/gif"),
        "{}",
        kept.extracted.markdown
    );

    let page = shaped_extract(
        fixture!("shaping"),
        &base(),
        &Shape {
            only_main_content: false,
            ..Shape::default()
        },
    )
    .unwrap();
    assert!(!page.html.contains("data:"), "{}", page.html);
    assert!(
        !page.extracted.markdown.contains("data:"),
        "{}",
        page.extracted.markdown
    );
}

#[test]
fn bad_selector_is_error() {
    let include = Shape {
        include_tags: vec!["div[".into()],
        ..Shape::default()
    };
    assert_eq!(
        shape_html("<p>x</p>", &include),
        Err(ShapeError::BadSelector("div[".into()))
    );

    let exclude = Shape {
        exclude_tags: vec!["p".into(), "div{".into()],
        ..Shape::default()
    };
    assert_eq!(
        shape_html("<p>x</p>", &exclude),
        Err(ShapeError::BadSelector("div{".into()))
    );
}

#[test]
fn main_content_html_is_clean_fragment() {
    let page = shaped_extract(fixture!("shaping"), &base(), &Shape::default()).unwrap();
    assert!(page.html.contains("The article body"), "{}", page.html);
    assert!(
        !page.html.contains("Sidebar subscription pitch"),
        "{}",
        page.html
    );
    assert!(
        !page.html.to_lowercase().contains("<script"),
        "{}",
        page.html
    );
}

#[test]
fn shaping_never_panics_on_odd_input() {
    for html in [
        "",
        "<",
        "<<<>>>",
        "<html",
        "\0\u{feff}",
        "<div><p>unclosed",
        "plain text",
        "<template><script>alert(1)</script></template>",
    ] {
        let _ = shape_html(html, &Shape::default());
        let _ = shaped_extract(html, &base(), &Shape::default());
    }

    let huge = format!("<p>{}</p>", "word ".repeat(200_000));
    let start = std::time::Instant::now();
    let shaped = shape_html(&huge, &Shape::default()).unwrap();
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
    let _ = shaped.len();
}

fn full(include: &[&str], exclude: &[&str]) -> Shape {
    Shape {
        only_main_content: false,
        include_tags: include.iter().map(|s| (*s).into()).collect(),
        exclude_tags: exclude.iter().map(|s| (*s).into()).collect(),
        ..Shape::default()
    }
}

#[test]
fn nested_include_output_is_bounded() {
    let start = std::time::Instant::now();
    // 400 levels fit under the depth cap; 2000 do not and must fail fast.
    for (n, fits) in [(400, true), (2000, false)] {
        let html = format!("{}x{}", "<div>".repeat(n), "</div>".repeat(n));
        match shape_html(&html, &full(&["div"], &[])) {
            Ok(out) => assert!(
                fits && out.len() < 3 * html.len(),
                "{} vs {}",
                out.len(),
                html.len()
            ),
            Err(e) => assert!(!fits && e == ShapeError::TooLarge),
        }
    }
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn include_does_not_duplicate_nested_matches() {
    let html = "<article><p>once only</p></article>";
    let out = shape_html(html, &full(&["p", "article"], &[])).unwrap();
    assert_eq!(out.matches("once only").count(), 1, "{out}");
}

#[test]
fn oversized_output_or_input_is_too_large() {
    let html = "<p>x</p>".repeat(600_000); // 4.8 MB, under the input cap, over the output cap
    assert_eq!(
        shape_html(&html, &full(&["p"], &[])),
        Err(ShapeError::TooLarge)
    );
    let big = "a".repeat(5 * 1024 * 1024 + 1);
    assert_eq!(
        shape_html(&big, &Shape::default()),
        Err(ShapeError::TooLarge)
    );
}

#[test]
fn deep_nesting_is_too_large_and_fast() {
    let html = format!("{}x", "<div>".repeat(100_000));
    for only_main_content in [true, false] {
        let shape = Shape {
            only_main_content,
            ..Shape::default()
        };
        let start = std::time::Instant::now();
        assert_eq!(
            shaped_extract(&html, &base(), &shape),
            Err(ShapeError::TooLarge)
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }
}

#[test]
fn selector_caps() {
    let many: Vec<String> = (0..33).map(|i| format!("p.c{i}")).collect();
    let shape = Shape {
        include_tags: many[..20].to_vec(),
        exclude_tags: many[20..].to_vec(),
        ..Shape::default()
    };
    assert_eq!(
        shape_html("<p>x</p>", &shape),
        Err(ShapeError::BadSelector("p.c32".into()))
    );
    let long = format!("p.{}", "a".repeat(300));
    let shape = Shape {
        include_tags: vec!["p".into(), long.clone()],
        ..Shape::default()
    };
    assert_eq!(
        shape_html("<p>x</p>", &shape),
        Err(ShapeError::BadSelector(long))
    );
    let ok = Shape {
        include_tags: many[..32].to_vec(),
        ..Shape::default()
    };
    assert!(shape_html("<p>x</p>", &ok).is_ok());
}

#[test]
fn bad_selector_reports_offender_among_many() {
    let shape = Shape {
        exclude_tags: vec!["p".into(), "a".into(), "b[".into(), "i".into()],
        ..Shape::default()
    };
    assert_eq!(
        shape_html("<p>x</p>", &shape),
        Err(ShapeError::BadSelector("b[".into()))
    );
}

const EVASIONS: &str = "<html><body><p>keep this visible text</p>\
<a href=\"JaVaScRiPt:alert(1)\">u1</a>\
<a href=\"java&#9;script:alert(2)\">u2</a>\
<a href=\"java&#10;script:alert(3)\">u3</a>\
<a href=\" \u{1}javascript:alert(4)\">u4</a>\
<a href=\"java\u{1}script:alert(5)\">u5</a>\
<a href=\"VBScript:x\">u6</a>\
<a href=\"DaTa:text/html,<b>evil</b>\">u7</a>\
<a href=\"data:image/png;base64,AAAA\">u8</a>\
<img src=\"data:image/svg+xml;base64,PHN2Zy8+\">\
<img src=\"javascript:img\" srcset=\"javascript:set 1x\">\
<video poster=\"javascript:p\"></video>\
<blockquote cite=\"javascript:c\" longdesc=\"javascript:l\">quote</blockquote>\
<div style=\"background:url(javascript:x)\" background=\"x.png\" ping=\"http://t\" ONCLICK=\"a()\" onmouseover=\"b()\">styled</div>\
<form action=\"javascript:f\"><button formaction=\"javascript:g\">go</button></form>\
<svg><a xlink:href=\"javascript:s\"><text>svgtext</text></a></svg><math><mi>m</mi></math>\
<base href=\"http://evil/\"><meta http-equiv=\"refresh\" content=\"0;url=evil\"><link rel=\"stylesheet\" href=\"evil.css\">\
<canvas>c</canvas><applet code=\"x\"></applet>\
</body></html>";

const NEEDLES: &[&str] = &[
    "javascript",
    "vbscript",
    "data:text",
    "svg+xml",
    "data:image",
    "onclick",
    "onmouseover",
    "srcset",
    "style=",
    "poster=",
    "ping=",
    "formaction",
    "action=",
    "background=",
    "cite=",
    "longdesc=",
    "<svg",
    "<math",
    "<base",
    "<meta",
    "<link",
    "<canvas",
    "<applet",
    "xlink",
];

#[test]
fn shared_scrub_blocks_every_evasion_class() {
    for only_main_content in [false, true] {
        let shape = Shape {
            only_main_content,
            ..Shape::default()
        };
        let page = shaped_extract(EVASIONS, &base(), &shape).unwrap();
        for (what, out) in [("html", &page.html), ("markdown", &page.extracted.markdown)] {
            let lower = out.to_lowercase();
            for needle in NEEDLES {
                assert!(
                    !lower.contains(needle),
                    "main={only_main_content} {what} contains {needle}: {out}"
                );
            }
        }
        let md = &page.extracted.markdown;
        assert!(md.contains("keep this visible text"), "{md}");
    }
    let html = shape_html(EVASIONS, &full(&[], &[])).unwrap();
    assert!(html.contains("u7") && html.contains("quote"), "{html}");
}

#[test]
fn base64_images_kept_on_main_content_path_when_asked() {
    let html = r#"<html><body><article><p>Some real article text that is long enough to be kept as the main content of this page, with an image <img src="data:image/png;base64,AAAA" alt="pixel"> and a bad <img src="data:image/svg+xml;base64,PHN2Zy8+"> inside.</p></article></body></html>"#;
    let kept = shaped_extract(
        html,
        &base(),
        &Shape {
            remove_base64_images: false,
            ..Shape::default()
        },
    )
    .unwrap();
    assert!(kept.html.contains("data:image/png"), "{}", kept.html);
    assert!(kept.extracted.markdown.contains("data:image/png"));
    assert!(!kept.html.contains("svg+xml"), "{}", kept.html);
    let dropped = shaped_extract(html, &base(), &Shape::default()).unwrap();
    assert!(!dropped.html.contains("data:"), "{}", dropped.html);
}

#[test]
fn comparisons_in_scripts_do_not_look_like_nesting() {
    let html = format!(
        "<html><body><script>{}</script><svg>{}</svg><p>kept</p></body></html>",
        "for(i=0;i<n;i++){} ".repeat(20_000),
        "<path/>".repeat(20_000)
    );
    let out = shape_html(&html, &full(&[], &[])).unwrap();
    assert!(out.contains("kept"));
}
