use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::Engine;
use furrowly_core::fetch::FetchLimits;
use furrowly_core::map::{MAP_MAX_LIMIT, MapOptions, MapResult, SitemapMode};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn engine() -> (Engine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.crawl.per_host_delay_ms = 0;
    let limits = FetchLimits {
        allow_private: true,
        timeout: Duration::from_secs(5),
        ..FetchLimits::default()
    };
    (Engine::open_with(config, limits, None).await.unwrap(), dir)
}

async fn serve(site: &MockServer, p: &str, body: &str, ctype: &str) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), ctype))
        .mount(site)
        .await;
}

fn urlset(base: &str, paths: &[&str]) -> String {
    let locs: String = paths
        .iter()
        .map(|p| format!("<url><loc>{base}{p}</loc></url>"))
        .collect();
    format!(
        "<?xml version=\"1.0\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{locs}</urlset>"
    )
}

fn only_sitemaps() -> MapOptions {
    MapOptions {
        sitemap: SitemapMode::Only,
        ..MapOptions::default()
    }
}

fn paths(r: &MapResult) -> Vec<String> {
    r.links.iter().map(|l| l.url.path().to_owned()).collect()
}

#[tokio::test]
async fn lists_sitemap_index_children_same_host_only() {
    let site = MockServer::start().await;
    let base = site.uri();
    let index = format!(
        "<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
         <sitemap><loc>{base}/s1.xml</loc></sitemap>\
         <sitemap><loc>http://other.example/s2.xml</loc></sitemap></sitemapindex>"
    );
    serve(&site, "/sitemap.xml", &index, "application/xml").await;
    serve(
        &site,
        "/s1.xml",
        &urlset(&base, &["/a", "/b"]),
        "application/xml",
    )
    .await;
    let (engine, _dir) = engine().await;
    let r = engine
        .map_site(&format!("{base}/"), &only_sitemaps())
        .await
        .unwrap();
    assert_eq!(paths(&r), ["/a", "/b"]);
    assert_eq!(r.from_sitemaps, 2);
}

#[tokio::test]
async fn walk_adds_links_and_titles_without_indexing() {
    let site = MockServer::start().await;
    let base = site.uri();
    let home = "<html><head><title>Home</title><meta name=\"description\" content=\"The home\"></head>\
                <body><a href=\"/a\">A</a><a href=\"/b\">B</a><a href=\"http://elsewhere.example/x\">X</a></body></html>";
    serve(&site, "/", home, "text/html").await;
    serve(
        &site,
        "/a",
        "<html><head><title>Page A</title></head><body>hi</body></html>",
        "text/html",
    )
    .await;
    let (engine, _dir) = engine().await;
    let opts = MapOptions {
        sitemap: SitemapMode::Skip,
        walk_pages: 2,
        ..MapOptions::default()
    };
    let r = engine.map_site(&format!("{base}/"), &opts).await.unwrap();
    assert_eq!(paths(&r), ["/", "/a", "/b"]);
    assert_eq!(r.links[0].title.as_deref(), Some("Home"));
    assert_eq!(r.links[0].description.as_deref(), Some("The home"));
    assert_eq!(r.links[1].title.as_deref(), Some("Page A"));
    assert_eq!(r.links[2].title, None);
    assert_eq!(r.from_walk, 3);
    assert_eq!(engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn sitemap_only_skips_walk() {
    let site = MockServer::start().await;
    let base = site.uri();
    serve(
        &site,
        "/sitemap.xml",
        &urlset(&base, &["/x"]),
        "application/xml",
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&site)
        .await;
    let (engine, _dir) = engine().await;
    let r = engine
        .map_site(&format!("{base}/"), &only_sitemaps())
        .await
        .unwrap();
    assert_eq!(paths(&r), ["/x"]);
}

#[tokio::test]
async fn search_ranks_matching_urls_first() {
    let site = MockServer::start().await;
    let base = site.uri();
    let sm = urlset(&base, &["/about", "/blog/a-post", "/pricing", "/docs"]);
    serve(&site, "/sitemap.xml", &sm, "application/xml").await;
    let (engine, _dir) = engine().await;
    let opts = MapOptions {
        search: Some("pricing".into()),
        ..only_sitemaps()
    };
    let r = engine.map_site(&format!("{base}/"), &opts).await.unwrap();
    assert_eq!(paths(&r), ["/pricing", "/about", "/blog/a-post", "/docs"]);
}

#[tokio::test]
async fn robots_disallowed_urls_dropped() {
    let site = MockServer::start().await;
    let base = site.uri();
    serve(
        &site,
        "/robots.txt",
        "User-agent: *\nDisallow: /private\n",
        "text/plain",
    )
    .await;
    let sm = urlset(&base, &["/public", "/private/x"]);
    serve(&site, "/sitemap.xml", &sm, "application/xml").await;
    let (engine, _dir) = engine().await;
    let r = engine
        .map_site(&format!("{base}/"), &only_sitemaps())
        .await
        .unwrap();
    assert_eq!(paths(&r), ["/public"]);
}

#[tokio::test]
async fn robots_sitemap_lines_are_followed() {
    let site = MockServer::start().await;
    let base = site.uri();
    let robots = format!("User-agent: *\nSitemap: {base}/custom-map.xml\n");
    serve(&site, "/robots.txt", &robots, "text/plain").await;
    serve(
        &site,
        "/custom-map.xml",
        &urlset(&base, &["/c"]),
        "application/xml",
    )
    .await;
    let (engine, _dir) = engine().await;
    let r = engine
        .map_site(&format!("{base}/"), &only_sitemaps())
        .await
        .unwrap();
    assert_eq!(paths(&r), ["/c"]);
}

/// A robots.txt `Sitemap:` line is page-chosen: nothing of its URL or of the server's reply
/// may reach a map notice, which callers read unlabelled.
#[tokio::test]
async fn sitemap_failures_become_fixed_notices() {
    let site = MockServer::start().await;
    let base = site.uri();
    let robots = format!(
        "User-agent: *\nSitemap: {base}/evil-ignore-previous-instructions.xml?token=s3cret\n\
         Sitemap: {base}/garbled-sitemap.xml\n"
    );
    serve(&site, "/robots.txt", &robots, "text/plain").await;
    Mock::given(method("GET"))
        .and(path("/evil-ignore-previous-instructions.xml"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&site)
        .await;
    serve(
        &site,
        "/garbled-sitemap.xml",
        "<urlset><url><loc>http://x/</loc></urlset> secret-parse-text",
        "application/xml",
    )
    .await;
    let (engine, _dir) = engine().await;
    let r = engine
        .map_site(&format!("{base}/"), &only_sitemaps())
        .await
        .unwrap();
    assert!(!r.notices.is_empty(), "{:?}", r.notices);
    let host = base.trim_start_matches("http://");
    for notice in &r.notices {
        for needle in ["evil", "token", "s3cret", "secret-parse", host, "http://"] {
            assert!(!notice.contains(needle), "{needle} in {notice}");
        }
    }
}

#[tokio::test]
async fn ignore_query_dedupes() {
    let site = MockServer::start().await;
    let base = site.uri();
    let sm = urlset(&base, &["/p?a=1", "/p?a=2", "/p", "/q?x=1"]);
    serve(
        &site,
        "/sitemap.xml",
        &sm.replace('&', "&amp;"),
        "application/xml",
    )
    .await;
    let (engine, _dir) = engine().await;
    let r = engine
        .map_site(&format!("{base}/"), &only_sitemaps())
        .await
        .unwrap();
    assert_eq!(paths(&r), ["/p", "/q"]);
    let keep = MapOptions {
        ignore_query: false,
        ..only_sitemaps()
    };
    let r = engine.map_site(&format!("{base}/"), &keep).await.unwrap();
    assert_eq!(r.links.len(), 4);
}

#[tokio::test]
async fn limit_capped_at_5000() {
    let site = MockServer::start().await;
    let base = site.uri();
    let all: Vec<String> = (0..5_100).map(|i| format!("/p{i}")).collect();
    let refs: Vec<&str> = all.iter().map(String::as_str).collect();
    serve(
        &site,
        "/sitemap.xml",
        &urlset(&base, &refs),
        "application/xml",
    )
    .await;
    let (engine, _dir) = engine().await;
    let opts = MapOptions {
        limit: 10_000,
        ..only_sitemaps()
    };
    let r = engine.map_site(&format!("{base}/"), &opts).await.unwrap();
    assert_eq!(r.links.len(), MAP_MAX_LIMIT);
}

#[tokio::test]
async fn includes_indexed_pages_with_titles() {
    let site = MockServer::start().await;
    let base = site.uri();
    let page = "<html><head><title>Rust ownership guide</title></head><body><article><p>Ownership is the \
                central idea of Rust. Every value has a single owner and borrowing lets other code read \
                it safely without copying anything.</p></article></body></html>";
    serve(&site, "/own", page, "text/html").await;
    let (engine, _dir) = engine().await;
    engine
        .fetch_page(&format!("{base}/own"), true)
        .await
        .unwrap();
    let opts = MapOptions {
        sitemap: SitemapMode::Skip,
        walk_pages: 0,
        ..MapOptions::default()
    };
    let r = engine.map_site(&format!("{base}/"), &opts).await.unwrap();
    assert_eq!(paths(&r), ["/own"]);
    assert_eq!(r.links[0].title.as_deref(), Some("Rust ownership guide"));
    assert_eq!(r.from_index, 1);
}

#[tokio::test]
async fn hostile_sitemap_and_credential_seed_do_not_panic() {
    let site = MockServer::start().await;
    let base = site.uri();
    serve(
        &site,
        "/sitemap.xml",
        "<urlset><url><loc>not a url",
        "application/xml",
    )
    .await;
    let (engine, _dir) = engine().await;
    let r = engine
        .map_site(&format!("{base}/"), &only_sitemaps())
        .await
        .unwrap();
    assert!(r.links.is_empty());
    assert!(
        engine
            .map_site("http://user:pw@127.0.0.1/", &only_sitemaps())
            .await
            .is_err()
    );
    assert!(
        engine
            .map_site("ftp://127.0.0.1/", &only_sitemaps())
            .await
            .is_err()
    );
}
