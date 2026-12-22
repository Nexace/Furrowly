//! Browser pages: search, reader, feedback, OpenSearch and the stylesheet, through the full
//! `router()` (guard included) with a wiremock SearXNG provider and a wiremock site.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, StatusCode};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions, Mode};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::schedule::ManualClock;
use furrowly_http::{ApiState, router};
use furrowly_testkit::searxng_response;
use tempfile::TempDir;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PORT: u16 = 47615;
const HOST: &str = "127.0.0.1:47615";
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";
const REL: &str = r#"rel="noopener noreferrer nofollow""#;
const DAY: i64 = 86_400;

const ARTICLE: &str = "<html><head><title>Rust ownership guide</title></head><body><article>\
<h1>Rust ownership guide</h1>\
<p>Ownership is the central idea of Rust. Every value has a single owner, and the value is \
dropped when its owner goes out of scope. Borrowing lets other code read the value safely.</p>\
<p>The borrow checker verifies these rules at compile time, so programs avoid data races \
and dangling pointers without a garbage collector running in the background.</p>\
</article></body></html>";

const LINKS: &str = "<html><head><title>Links</title></head><body><article><h1>Links</h1>\
<p>This paragraph about ownership and the borrow checker links to <a \
href=\"http://localhost:47615/read?url=y\">own page</a>, to <a \
href=\"http://127.0.0.1:47615/search?q=x\">own search</a> and to <a \
href=\"https://external.example/z\">external page</a>, and is long enough for extraction to \
keep it as the main content of the page. A second sentence makes the paragraph survive.</p>\
</article></body></html>";

const HOSTILE: &str = "<html><head><title>Hostile &lt;b&gt;title&lt;/b&gt;</title></head><body><article>\
<h1>Hostile page</h1>\
<p>The text &lt;script&gt;alert(1)&lt;/script&gt; sits in a long paragraph about the borrow checker \
and ownership so that extraction keeps it as the main content of this page. A <a \
href=\"javascript:alert(2)\">bad link</a> and a <a href=\"https://outer.example/\">outer <a \
href=\"https://inner.example/\">inner</a></a> and a <a href=\"data:text/html,x\">data link</a> \
follow, then an image <img src=\"x\" onerror=\"alert(3)\"> ends the paragraph here.</p>\
<pre><code>&lt;script&gt;alert(4)&lt;/script&gt;</code></pre>\
<p>A second paragraph about ownership and borrowing keeps the readability pass happy.</p>\
</article></body></html>";

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// What a browser makes of text or an attribute value: numeric entities (askama writes
/// `&#60;` and `&#38;`) and the five named ones.
fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|&e| e <= 8) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let decoded = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => name
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// How askama writes `s` as HTML text.
fn esc(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '<' => "&#60;".to_owned(),
            '>' => "&#62;".to_owned(),
            '&' => "&#38;".to_owned(),
            '"' => "&#34;".to_owned(),
            '\'' => "&#39;".to_owned(),
            c => c.to_string(),
        })
        .collect()
}

/// The decoded `value="..."` of the first input named `name`.
fn input_value(html: &str, name: &str) -> String {
    let needle = format!(r#"name="{name}" value=""#);
    let at = html.find(&needle).expect(name);
    let rest = &html[at + needle.len()..];
    unescape(&rest[..rest.find('"').unwrap()])
}

struct Link {
    title: String,
    url: String,
    snippet: String,
}

fn link(url: &str, title: &str, snippet: &str) -> Link {
    Link {
        title: title.to_owned(),
        url: url.to_owned(),
        snippet: snippet.to_owned(),
    }
}

/// A SearXNG reply listing `links`.
fn live_reply(links: &[Link]) -> ResponseTemplate {
    let hits: Vec<_> = links
        .iter()
        .map(|l| (l.url.as_str(), l.title.as_str(), l.snippet.as_str()))
        .collect();
    searxng_response(&hits)
}

struct Opts {
    port: u16,
    clock: Option<Arc<ManualClock>>,
    record_history: bool,
    allow_private: bool,
    /// The live provider answers with this status instead of results.
    live_status: Option<u16>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            port: PORT,
            clock: None,
            record_history: true,
            allow_private: true,
            live_status: None,
        }
    }
}

struct Env {
    app: Router,
    engine: Arc<Engine>,
    site: MockServer,
    live: MockServer,
    _dir: TempDir,
}

async fn env() -> Env {
    env_with(Opts::default(), &[]).await
}

async fn env_with(opts: Opts, links: &[Link]) -> Env {
    let site = MockServer::start().await;
    for (p, body) in [
        ("/doc", ARTICLE),
        ("/doc2", ARTICLE),
        ("/hostile", HOSTILE),
        ("/links", LINKS),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8"),
            )
            .mount(&site)
            .await;
    }
    let live = MockServer::start().await;
    let reply = match opts.live_status {
        Some(code) => ResponseTemplate::new(code),
        None => live_reply(links),
    };
    Mock::given(method("GET"))
        .respond_with(reply)
        .mount(&live)
        .await;

    let dir = TempDir::new().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: vec![ProviderConfig::Searxng {
            base_url: live.uri(),
        }],
        record_history: opts.record_history,
        ..Config::default()
    };
    let addr: SocketAddr = *site.address();
    let mut options = EngineOptions {
        limits: FetchLimits {
            allow_private: opts.allow_private,
            timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        },
        egress_policy: EgressPolicy {
            allow: vec![addr],
            ..EgressPolicy::default()
        },
        ..EngineOptions::default()
    };
    if let Some(clock) = opts.clock {
        options.clock = clock;
    }
    let engine = Arc::new(Engine::open_with_options(config, options).await.unwrap());
    let state = ApiState {
        engine: engine.clone(),
        token: Arc::new(RwLock::new(TOK.to_string())),
        port: opts.port,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
        last_search: Default::default(),
    };
    Env {
        app: router(state),
        engine,
        site,
        live,
        _dir: dir,
    }
}

impl Env {
    fn url(&self, p: &str) -> String {
        format!("{}{p}", self.site.uri())
    }

    async fn index(&self, p: &str) {
        self.engine.fetch_page(&self.url(p), true).await.unwrap();
    }

    async fn live_calls(&self) -> usize {
        self.live.received_requests().await.unwrap().len()
    }

    async fn site_calls(&self) -> usize {
        self.site.received_requests().await.unwrap().len()
    }

    async fn history(&self) -> Vec<String> {
        let all = self.engine.history("", 50).await.unwrap();
        all.into_iter().map(|h| h.query).collect()
    }

    /// Sends `r` as a browser signed in to the pages: with the session cookie unless `r`
    /// carries a cookie of its own. Signed-out requests are in `tests/session.rs`.
    async fn send(&self, mut r: Request<Body>) -> Response<Body> {
        if !r.headers().contains_key("cookie") {
            let session = format!(
                "furrowly_session={}",
                furrowly_http::guard::session_value(TOK)
            );
            r.headers_mut().insert("cookie", session.parse().unwrap());
        }
        self.app.clone().oneshot(r).await.unwrap()
    }

    async fn get(&self, uri: &str) -> Response<Body> {
        self.send(get(uri).body(Body::empty()).unwrap()).await
    }
}

fn get(uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header("host", HOST)
}

/// A form post as a browser makes it from one of these pages.
fn form(uri: &str, body: &str) -> axum::http::request::Builder {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", HOST)
        .header("origin", format!("http://{HOST}"))
        .header("sec-fetch-site", "same-origin")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("content-length", body.len())
}

fn with(b: axum::http::request::Builder, body: &str) -> Request<Body> {
    b.body(Body::from(body.to_owned())).unwrap()
}

async fn text(resp: Response<Body>) -> String {
    let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(b.to_vec()).unwrap()
}

fn header(resp: &Response<Body>, name: &str) -> String {
    resp.headers()[name].to_str().unwrap().to_owned()
}

/// The text of every `<a ...>` start tag.
fn anchors(html: &str) -> Vec<&str> {
    html.match_indices("<a ")
        .map(|(i, _)| &html[i..i + html[i..].find('>').unwrap()])
        .collect()
}

/// The decoded value of every `href="..."` in the page.
fn hrefs(html: &str) -> Vec<String> {
    html.match_indices("href=\"")
        .map(|(i, m)| {
            let rest = &html[i + m.len()..];
            unescape(&rest[..rest.find('"').unwrap()])
        })
        .collect()
}

/// No script, frame, inline style or event handler in any tag, and every link is http(s),
/// mailto or a page of this server.
fn assert_no_active_content(html: &str) {
    let lower = html.to_ascii_lowercase();
    for bad in ["<script", "<iframe", "<object", "<embed", "<svg", "<img"] {
        assert!(!lower.contains(bad), "{bad} in {html}");
    }
    for (i, _) in lower.match_indices('<') {
        let tag = &lower[i..i + lower[i..].find('>').expect("closed tag")];
        assert!(!tag.contains(" style="), "{tag}");
        let handler = tag
            .split_whitespace()
            .skip(1)
            .any(|attr| attr.starts_with("on") && attr.contains('='));
        assert!(!handler, "{tag}");
    }
    for href in hrefs(html) {
        let ok = ["/", "http://", "https://", "mailto:"]
            .iter()
            .any(|p| href.starts_with(p));
        assert!(ok, "{href}");
    }
}

// ---- search --------------------------------------------------------------------------

#[tokio::test]
async fn search_page_escapes_query_and_results() {
    let evil = "<img src=x onerror=alert(1)>";
    let e = env_with(
        Opts::default(),
        &[
            link(
                "https://a.example/x",
                evil,
                "<script>alert(2)</script> snippet",
            ),
            link("https://b.example/\"><script>alert(3)</script>", "B", "b"),
        ],
    )
    .await;
    let resp = e.get("/search?q=%3Cb%3Ex%3C%2Fb%3E&mode=live").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(header(&resp, "content-type").starts_with("text/html"));
    let html = text(resp).await;
    assert!(html.contains(&esc("<b>x</b>")), "{html}");
    assert!(
        html.contains(&esc("<img src=x onerror=alert(1)>")),
        "{html}"
    );
    assert!(html.contains(&esc("<script>alert(2)</script>")), "{html}");
    for raw in ["<b>x</b>", "<img src=x", "<script>", "\"><script"] {
        assert!(!html.contains(raw), "{raw} in {html}");
    }
    assert_no_active_content(&html);
    assert!(html.contains(&format!("<title>{} — Furrowly</title>", esc("<b>x</b>"))));
}

#[tokio::test]
async fn provider_text_cannot_break_out_of_markup() {
    let e = env_with(
        Opts::default(),
        &[link(
            "https://a.example/",
            "\"><script>alert(1)</script>",
            "'><svg onload=alert(2)>",
        )],
    )
    .await;
    let html = text(e.get("/search?q=x").await).await;
    assert!(
        !html.contains("<script>") && !html.contains("<svg"),
        "{html}"
    );
    assert_no_active_content(&html);
}

#[tokio::test]
async fn plus_and_ampersand_survive_template() {
    let e = env().await;
    let html = text(e.get("/search?q=c%2B%2B%20%26%20rust").await).await;
    assert!(
        html.contains(&format!(r#"value="{}""#, esc("c++ & rust"))),
        "{html}"
    );
    assert_eq!(input_value(&html, "q"), "c++ & rust");
    assert_eq!(
        e.history().await,
        ["c++ & rust"],
        "the engine got the decoded query"
    );
    // `+` in a query string is a space; `%2B` is a plus.
    let html = text(e.get("/search?q=a+b").await).await;
    assert!(html.contains(r#"value="a b""#), "{html}");
    // The mode links and the vote forms carry the query back unchanged.
    let hrefs = hrefs(&html);
    assert!(
        hrefs.contains(&"/search?q=a+b&mode=live".to_owned()),
        "{hrefs:?}"
    );
}

#[tokio::test]
async fn cross_site_search_is_not_executed() {
    let e = env_with(Opts::default(), &[link("https://a.example/", "A", "a")]).await;
    e.index("/doc").await;
    let calls = e.site_calls().await;
    for site in ["cross-site", "same-site", "weird"] {
        let r = get("/search?q=rust%20%3Cb%3E&mode=live")
            .header("sec-fetch-site", site)
            .body(Body::empty())
            .unwrap();
        let resp = e.send(r).await;
        assert_eq!(resp.status(), StatusCode::OK, "{site}");
        let html = text(resp).await;
        assert!(
            html.contains(&format!("Search Furrowly for “{}”", esc("rust <b>"))),
            "{html}"
        );
        assert!(!html.contains("class=\"result\""), "{html}");
        // The way forward is a same-origin link the user clicks.
        let next = "/search?q=rust+%3Cb%3E&mode=live";
        assert!(hrefs(&html).contains(&next.to_owned()), "{html}");
        assert_no_active_content(&html);
    }
    assert_eq!(e.live_calls().await, 0, "no live search");
    assert_eq!(e.site_calls().await, calls, "no fetch");
    assert!(e.history().await.is_empty(), "no history");
    // The link, followed from the page, is a same-origin request and runs.
    let r = get("/search?q=rust+%3Cb%3E&mode=live")
        .header("sec-fetch-site", "same-origin")
        .body(Body::empty())
        .unwrap();
    let html = text(e.send(r).await).await;
    assert!(html.contains("class=\"result\""), "{html}");
    assert_eq!(e.live_calls().await, 1);
    assert_eq!(e.history().await, ["rust <b>"]);
}

#[tokio::test]
async fn confirm_page_leaves_the_index_alone() {
    let e = env().await;
    e.index("/doc").await;
    let before = e.engine.inspect(&e.url("/doc")).await.unwrap().unwrap().doc;
    let r = get("/search?q=ownership&mode=local")
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let html = text(e.send(r).await).await;
    assert!(html.contains("Search Furrowly for"));
    let after = e.engine.inspect(&e.url("/doc")).await.unwrap().unwrap().doc;
    assert_eq!(
        before.access_count, after.access_count,
        "a search touches hits"
    );
    assert_eq!(before.last_accessed, after.last_accessed);
}

#[tokio::test]
async fn omnibox_search_executes_and_records() {
    let e = env_with(
        Opts::default(),
        &[link("https://a.example/", "Alpha result", "snippet")],
    )
    .await;
    let r = get("/search?q=%20rust%20")
        .header("sec-fetch-site", "none")
        .body(Body::empty())
        .unwrap();
    let html = text(e.send(r).await).await;
    assert!(html.contains("Alpha result"), "{html}");
    assert_eq!(e.history().await, ["rust"], "trimmed");
    assert_eq!(e.live_calls().await, 1);
}

#[tokio::test]
async fn history_is_not_recorded_when_off() {
    let e = env_with(
        Opts {
            record_history: false,
            ..Opts::default()
        },
        &[link("https://a.example/", "Alpha result", "s")],
    )
    .await;
    let html = text(e.get("/search?q=rust").await).await;
    assert!(html.contains("Alpha result"));
    assert!(e.history().await.is_empty());
}

#[tokio::test]
async fn empty_and_oversized_queries_run_nothing() {
    let e = env().await;
    for uri in [
        "/",
        "/search",
        "/search?q=",
        "/search?q=%20%20",
        "/search?mode=live",
    ] {
        let resp = e.get(uri).await;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let html = text(resp).await;
        assert!(html.contains("<form"), "{uri}");
        assert!(!html.contains("No results"), "{uri}");
    }
    let long = "a".repeat(513);
    let resp = e.get(&format!("/search?q={long}")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let html = text(resp).await;
    assert!(html.contains("too long") && !html.contains(&long));
    let fits = "a".repeat(512);
    assert_eq!(
        e.get(&format!("/search?q={fits}")).await.status(),
        StatusCode::OK
    );
    assert_eq!(e.live_calls().await, 1, "only the 512-character query ran");
}

#[tokio::test]
async fn results_show_provenance_and_dates() {
    let clock = Arc::new(ManualClock::new(now_secs() - 3 * DAY - 3600));
    let e = env_with(
        Opts {
            clock: Some(clock),
            ..Opts::default()
        },
        &[],
    )
    .await;
    e.index("/doc").await;
    e.live.reset().await;
    let links = [
        link(
            "https://elsewhere.example/page",
            "Elsewhere page",
            "found on the web",
        ),
        link(&e.url("/doc"), "Ownership live title", "live snippet"),
    ];
    Mock::given(method("GET"))
        .respond_with(live_reply(&links))
        .mount(&e.live)
        .await;
    let html = text(e.get("/search?q=ownership").await).await;
    assert!(
        html.contains(r#"<span class="badge live">Live</span> <span class="prov">SearXNG</span>"#),
        "{html}"
    );
    assert!(
        html.contains(
            r#"<span class="badge cached">Cached</span> <span class="prov">3 days ago · also on SearXNG</span>"#
        ),
        "{html}"
    );

    let html = text(e.get("/search?q=ownership&mode=local").await).await;
    assert!(
        html.contains(
            r#"<span class="badge cached">Cached</span> <span class="prov">3 days ago</span>"#
        ),
        "{html}"
    );
    assert!(
        !html.contains("also on") && !html.contains("Live"),
        "{html}"
    );
}

#[tokio::test]
async fn result_links_are_noreferrer() {
    let e = env_with(
        Opts::default(),
        &[
            link("https://a.example/1", "One", "s"),
            link("https://b.example/2", "Two", "s"),
        ],
    )
    .await;
    e.index("/doc").await;
    let html = text(e.get("/search?q=ownership").await).await;
    let tags = anchors(&html);
    assert!(tags.len() >= 8, "{tags:?}");
    for tag in &tags {
        assert!(tag.contains(REL), "{tag}");
    }
    let page = text(e.get("/").await).await;
    assert!(anchors(&page).iter().all(|a| a.contains(REL)));
    // Every external href is http(s).
    for href in hrefs(&html) {
        assert!(
            href.starts_with("http://") || href.starts_with("https://") || href.starts_with('/'),
            "{href}"
        );
    }
}

#[tokio::test]
async fn result_urls_with_other_schemes_are_never_hrefs() {
    // The providers refuse most of these; the page does not rely on that (see the unit tests).
    let e = env_with(
        Opts::default(),
        &[
            link("javascript:alert(1)", "JS", "s"),
            link("data:text/html,<script>alert(1)</script>", "Data", "s"),
            link("https://ok.example/", "OK", "s"),
        ],
    )
    .await;
    let html = text(e.get("/search?q=x").await).await;
    assert!(
        !html.contains("javascript:") && !html.contains("data:text"),
        "{html}"
    );
    assert!(html.contains(r#"href="https://ok.example/""#), "{html}");
}

#[tokio::test]
async fn notices_rendered() {
    let e = env_with(
        Opts {
            live_status: Some(403),
            ..Opts::default()
        },
        &[],
    )
    .await;
    let html = text(e.get("/search?q=rust&mode=live").await).await;
    assert!(html.contains(r#"<p class="notice">SearXNG: "#), "{html}");
    assert!(html.contains("No results"), "{html}");
}

#[tokio::test]
async fn modes_filter_and_unknown_mode_is_hybrid() {
    let e = env_with(
        Opts::default(),
        &[link("https://a.example/1", "Live one", "s")],
    )
    .await;
    e.index("/doc").await;
    let calls = e.live_calls().await;
    for mode in ["local", "offline"] {
        let html = text(e.get(&format!("/search?q=ownership&mode={mode}")).await).await;
        assert!(html.contains("Rust ownership guide") && !html.contains("Live one"));
    }
    assert_eq!(
        e.live_calls().await,
        calls,
        "local and offline never go online"
    );
    let html = text(e.get("/search?q=ownership&mode=live").await).await;
    assert!(
        html.contains("Live one") && !html.contains("Rust ownership guide"),
        "{html}"
    );
    let html = text(e.get("/search?q=ownership&mode=nonsense").await).await;
    assert!(
        html.contains("Live one") && html.contains("Rust ownership guide"),
        "{html}"
    );
    for label in ["Hybrid", "Web", "Local", "Offline"] {
        assert!(html.contains(&format!(">{label}</a>")), "{label}");
    }
    assert!(html.contains(r#"aria-current="page">Hybrid</a>"#), "{html}");
    let html = text(e.get("/search?q=ownership&mode=live").await).await;
    assert!(html.contains(r#"aria-current="page">Web</a>"#), "{html}");
}

#[tokio::test]
async fn twenty_results_stay_small() {
    let long = "word ".repeat(400);
    let links: Vec<Link> = (0..30)
        .map(|i| {
            link(
                &format!("https://site{i}.example/a/long/path/{}", "x".repeat(60)),
                &format!("Title {i} {}", "T".repeat(500)),
                &long,
            )
        })
        .collect();
    let e = env_with(Opts::default(), &links).await;
    let html = text(e.get("/search?q=words&mode=live").await).await;
    assert_eq!(html.matches("class=\"result\"").count(), 20);
    assert!(html.contains("page=2"), "pagination next link: {html}");
    assert!(html.len() < 200 * 1024, "{} bytes", html.len());
    assert!(!html.contains(&"word ".repeat(100)), "snippets are cut");
    assert!(!html.contains(&"T".repeat(250)), "titles are cut");
    assert!(html.contains('…'));
    let page2 = text(e.get("/search?q=words&mode=live&page=2").await).await;
    assert_eq!(page2.matches("class=\"result\"").count(), 10);
    assert!(page2.contains("Previous"), "{page2}");
}

// ---- reader --------------------------------------------------------------------------

#[tokio::test]
async fn read_uses_cache_only_on_get() {
    let e = env().await;
    let url = e.url("/doc");
    let uri = format!("/read?url={}", urlencode(&url));
    let resp = e.get(&uri).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let html = text(resp).await;
    assert!(html.contains("Not in your index"), "{html}");
    assert!(
        html.contains(r#"<form action="/read" method="post">"#),
        "{html}"
    );
    assert_eq!(e.site_calls().await, 0, "GET never fetches");

    e.index("/doc").await;
    let calls = e.site_calls().await;
    let html = text(e.get(&uri).await).await;
    assert!(html.contains("Rust ownership guide"), "{html}");
    assert!(html.contains("Untrusted page content"), "{html}");
    assert!(
        html.contains("Shown as text-only; scripts never run"),
        "{html}"
    );
    assert!(html.contains("Cached ·"), "{html}");
    assert_eq!(e.site_calls().await, calls, "GET never fetches");
    assert_no_active_content(&html);
}

#[tokio::test]
async fn read_from_another_site_confirms_and_touches_nothing() {
    let e = env().await;
    e.index("/doc").await;
    let url = e.url("/doc");
    let calls = e.site_calls().await;
    let before = e.engine.inspect(&url).await.unwrap().unwrap().doc;
    let uri = format!("/read?url={}", urlencode(&url));
    let r = get(&uri)
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let html = text(e.send(r).await).await;
    assert!(html.contains("Open the saved copy of"), "{html}");
    assert!(!html.contains("Rust ownership guide") && !html.contains("Untrusted"));
    assert!(hrefs(&html).contains(&uri), "{html}");
    let after = e.engine.inspect(&url).await.unwrap().unwrap().doc;
    assert_eq!(before.access_count, after.access_count);
    assert_eq!(e.site_calls().await, calls);
    // From the confirmation link the page opens, and that counts as an access.
    let r = get(&uri)
        .header("sec-fetch-site", "same-origin")
        .body(Body::empty())
        .unwrap();
    let html = text(e.send(r).await).await;
    assert!(html.contains("Rust ownership guide"));
    let after = e.engine.inspect(&url).await.unwrap().unwrap().doc;
    assert_eq!(after.access_count, before.access_count + 1);
}

#[tokio::test]
async fn read_rejects_missing_and_bad_urls() {
    let e = env().await;
    for uri in ["/read", "/read?url=", "/read?url=%20"] {
        assert_eq!(e.get(uri).await.status(), StatusCode::BAD_REQUEST, "{uri}");
    }
    let long = format!("https://a.example/{}", "x".repeat(2100));
    let uri = format!("/read?url={}", urlencode(&long));
    assert_eq!(e.get(&uri).await.status(), StatusCode::BAD_REQUEST);
    let resp = e.get("/read?url=not%20a%20url").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(text(resp).await.contains(r#"role="alert""#));
}

#[tokio::test]
async fn read_fetch_ssrf_blocked_returns_400() {
    let e = env_with(
        Opts {
            allow_private: false,
            ..Opts::default()
        },
        &[],
    )
    .await;
    let body = "url=http%3A%2F%2F127.0.0.1%3A9%2Fblocked";
    let resp = e.send(with(form("/read", body), body)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn read_post_requires_same_origin() {
    let e = env().await;
    let body = format!("url={}", urlencode(&e.url("/doc")));
    let resp = e
        .send(with(
            form("/read", &body).header("origin", "https://evil.example"),
            &body,
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(e.site_calls().await, 0, "nothing was fetched");
    let r = Request::builder()
        .method("POST")
        .uri("/read")
        .header("host", HOST)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.clone()))
        .unwrap();
    assert_eq!(e.send(r).await.status(), StatusCode::FORBIDDEN, "no Origin");
    assert_eq!(e.site_calls().await, 0);

    let resp = e.send(with(form("/read", &body), &body)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = header(&resp, "location");
    assert_eq!(location, format!("/read?url={}", urlencode(&e.url("/doc"))));
    let html = text(e.get(&location).await).await;
    assert!(
        html.contains("Rust ownership guide"),
        "the page is indexed: {html}"
    );
}

#[tokio::test]
async fn read_post_by_localhost_name() {
    let e = env().await;
    let body = format!("url={}", urlencode(&e.url("/doc")));
    let b = Request::builder()
        .method("POST")
        .uri("/read")
        .header("host", "localhost:47615")
        .header("origin", "http://localhost:47615")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("content-length", body.len());
    assert_eq!(e.send(with(b, &body)).await.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn read_post_refuses_what_the_engine_refuses() {
    let e = env_with(
        Opts {
            allow_private: false,
            ..Opts::default()
        },
        &[],
    )
    .await;
    for url in [
        e.url("/doc"),
        "javascript:alert(1)".into(),
        "file:///etc/passwd".into(),
    ] {
        let body = format!("url={}", urlencode(&url));
        let resp = e.send(with(form("/read", &body), &body)).await;
        // The page is the not-cached one, and the status says the fetch failed.
        assert!(
            resp.status().is_client_error() || resp.status().is_server_error(),
            "{url}"
        );
        let status = resp.status();
        let html = text(resp).await;
        assert!(html.contains("Not in your index"), "{url}: {html}");
        assert!(html.contains(r#"role="alert""#), "{url}: {html}");
        if url.starts_with("javascript:") {
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "an address the engine cannot parse"
            );
        }
    }
    let resp = e
        .send(with(
            form("/read", "url=not%20a%20url"),
            "url=not%20a%20url",
        ))
        .await;
    assert_eq!(
        resp.status(),
        e.get("/read?url=not%20a%20url").await.status()
    );
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "same status as GET /read"
    );
    assert_eq!(
        e.site_calls().await,
        0,
        "the private target was never contacted"
    );
    let resp = e.send(with(form("/read", "url="), "url=")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let long = format!("url=https://a.example/{}", "x".repeat(2100));
    let resp = e.send(with(form("/read", &long), &long)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn read_renders_sanitized_html() {
    let e = env().await;
    e.index("/hostile").await;
    let md = e
        .engine
        .cached_page(&e.url("/hostile"))
        .await
        .unwrap()
        .unwrap()
        .markdown;
    assert!(
        md.contains("<script>"),
        "the fixture must carry hostile text: {md}"
    );
    let uri = format!("/read?url={}", urlencode(&e.url("/hostile")));
    let html = text(e.get(&uri).await).await;
    // The body is the renderer's output: named entities.
    assert!(
        html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{html}"
    );
    assert!(
        html.contains("&lt;script&gt;alert(4)&lt;/script&gt;"),
        "{html}"
    );
    assert_no_active_content(&html);
    for href in hrefs(&html) {
        assert!(
            href.starts_with("http://") || href.starts_with("https://") || href.starts_with('/'),
            "{href}"
        );
    }
    for tag in anchors(&html) {
        assert!(tag.contains(REL), "{tag}");
    }
    // Nested anchors are flattened: every `<a` has its `</a>`.
    assert_eq!(html.matches("<a ").count(), html.matches("</a>").count());
    // The page's own title is text, not markup.
    assert!(
        html.contains(&format!("Hostile {}", esc("<b>title</b>"))),
        "{html}"
    );
    assert!(!html.contains("<b>title"), "{html}");
}

// ---- feedback ------------------------------------------------------------------------

#[tokio::test]
async fn feedback_requires_same_origin_and_redirects() {
    let e = env().await;
    e.index("/doc").await;
    let url = e.url("/doc");
    let body = format!("q=ownership&url={}&vote=up", urlencode(&url));
    let resp = e
        .send(with(
            form("/feedback", &body).header("origin", "https://evil.example"),
            &body,
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let html = text(e.get("/search?q=ownership&mode=local").await).await;
    assert!(
        !html.contains(r#"aria-pressed="true""#),
        "no vote yet: {html}"
    );

    let resp = e.send(with(form("/feedback", &body), &body)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(header(&resp, "location"), "/search?q=ownership");
    let html = text(e.get("/search?q=ownership&mode=local").await).await;
    assert!(
        html.contains(r#"value="clear" aria-pressed="true""#),
        "{html}"
    );

    let body = format!("q=ownership&url={}&vote=clear&mode=local", urlencode(&url));
    let resp = e.send(with(form("/feedback", &body), &body)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header(&resp, "location"),
        "/search?q=ownership&mode=local&voted=1"
    );
    let html = text(e.get("/search?q=ownership&mode=local").await).await;
    assert!(!html.contains(r#"aria-pressed="true""#), "{html}");
    let body = format!("q=c%2B%2B+%26+x&url={}&vote=down", urlencode(&url));
    let resp = e.send(with(form("/feedback", &body), &body)).await;
    assert_eq!(header(&resp, "location"), "/search?q=c%2B%2B+%26+x");
}

#[tokio::test]
async fn voting_reuses_cached_results_without_search_or_history() {
    let e = env_with(
        Opts::default(),
        &[link("https://a.example/1", "Live one", "s")],
    )
    .await;
    let html = text(e.get("/search?q=ownership&mode=live").await).await;
    assert!(html.contains("Live one"), "{html}");
    assert_eq!(e.live_calls().await, 1);
    assert_eq!(e.history().await, ["ownership"]);

    let vote_url = "https://a.example/1";
    let body = format!("q=ownership&url={}&vote=up&mode=live", urlencode(vote_url));
    let resp = e.send(with(form("/feedback", &body), &body)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = header(&resp, "location");
    assert_eq!(location, "/search?q=ownership&mode=live&voted=1");

    let html = text(e.get(&location).await).await;
    assert!(html.contains("Live one"), "{html}");
    assert!(
        html.contains(r#"value="clear" aria-pressed="true""#),
        "{html}"
    );
    assert_eq!(e.live_calls().await, 1, "voting did not call the provider");
    assert_eq!(
        e.history().await,
        ["ownership"],
        "voting did not record another history entry"
    );
}

#[tokio::test]
async fn feedback_validates_its_fields() {
    let e = env().await;
    let url = urlencode("https://a.example/x");
    let long_q = "q".repeat(513);
    let long_url = urlencode(&format!("https://a.example/{}", "x".repeat(2100)));
    for body in [
        format!("url={url}&vote=up"),
        format!("q=&url={url}&vote=up"),
        format!("q={long_q}&url={url}&vote=up"),
        "q=rust&vote=up".to_owned(),
        format!("q=rust&url={long_url}&vote=up"),
        "q=rust&url=javascript%3Aalert(1)&vote=up".to_owned(),
        "q=rust&url=file%3A%2F%2F%2Fetc%2Fpasswd&vote=up".to_owned(),
        "q=rust&url=%2Fread&vote=up".to_owned(),
        format!("q=rust&url={url}"),
        format!("q=rust&url={url}&vote=sideways"),
        format!("q=rust&url={url}&vote="),
    ] {
        let resp = e.send(with(form("/feedback", &body), &body)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
        assert!(header(&resp, "content-type").starts_with("text/plain"));
    }
}

// ---- guard on the form routes --------------------------------------------------------

#[tokio::test]
async fn form_routes_are_guarded_without_a_token() {
    let e = env().await;
    let body = format!("url={}", urlencode(&e.url("/doc")));
    let missing = |b: axum::http::request::Builder| with(b, &body);
    // Cross-site form post: Origin names another site.
    let r = missing(form("/read", &body).header("origin", "https://evil.example"));
    assert_eq!(e.send(r).await.status(), StatusCode::FORBIDDEN);
    // Sec-Fetch-Site says cross-site although the Origin is ours.
    let r = missing(form("/read", &body).header("sec-fetch-site", "cross-site"));
    assert_eq!(e.send(r).await.status(), StatusCode::FORBIDDEN);
    // `null` Origin (a sandboxed frame or a no-referrer quirk) is refused.
    let r = missing(form("/read", &body).header("origin", "null"));
    assert_eq!(e.send(r).await.status(), StatusCode::FORBIDDEN);
    // An extension Origin is not this server.
    let r = missing(form("/read", &body).header("origin", "chrome-extension://abc"));
    assert_eq!(e.send(r).await.status(), StatusCode::FORBIDDEN);
    // Wrong Content-Type.
    for ct in [
        "application/json",
        "text/plain",
        "multipart/form-data; boundary=x",
    ] {
        let r = missing(form("/read", &body).header("content-type", ct));
        assert_eq!(
            e.send(r).await.status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{ct}"
        );
    }
    // Wrong Host.
    let r = missing(form("/read", &body).header("host", "evil.example"));
    assert_eq!(e.send(r).await.status(), StatusCode::MISDIRECTED_REQUEST);
    // A big body, declared or not.
    let big = format!("url=https://a.example/{}", "x".repeat(17 * 1024));
    let resp = e.send(with(form("/read", &big), &big)).await;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let r = Request::builder()
        .method("POST")
        .uri("/feedback")
        .header("host", HOST)
        .header("origin", format!("http://{HOST}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(big.clone()))
        .unwrap();
    assert_eq!(e.send(r).await.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(e.site_calls().await, 0, "nothing got past the guard");
    // Errors are plain text, not JSON.
    let r = missing(form("/read", &body).header("origin", "null"));
    let resp = e.send(r).await;
    assert!(header(&resp, "content-type").starts_with("text/plain"));
    // Same origin, and the same-origin value of `Sec-Fetch-Site`, pass.
    let ok = e.send(missing(form("/read", &body))).await;
    assert_eq!(ok.status(), StatusCode::SEE_OTHER);
    let r = with(
        Request::builder()
            .method("POST")
            .uri("/read")
            .header("host", HOST)
            .header("origin", format!("http://{HOST}"))
            .header("content-type", "application/x-www-form-urlencoded"),
        &body,
    );
    assert_eq!(
        e.send(r).await.status(),
        StatusCode::SEE_OTHER,
        "no fetch metadata"
    );
}

#[tokio::test]
async fn the_exemption_covers_two_posts_only() {
    let e = env().await;
    // POST /search and /extract are the Tavily API and keep the token, even with a same-origin
    // form-shaped request.
    for p in [
        "/search",
        "/extract",
        "/v2/scrape",
        "/api/v1/index",
        "/api/v1/visit",
    ] {
        let r = with(form(p, "q=x"), "q=x");
        assert_eq!(e.send(r).await.status(), StatusCode::UNAUTHORIZED, "{p}");
    }
    // Other methods on the two form paths keep the old rules.
    let r = Request::builder()
        .method("PUT")
        .uri("/read")
        .header("host", HOST)
        .body(Body::empty())
        .unwrap();
    assert_eq!(e.send(r).await.status(), StatusCode::UNAUTHORIZED);
    let r = get("/feedback").body(Body::empty()).unwrap();
    assert_eq!(e.send(r).await.status(), StatusCode::UNAUTHORIZED);
}

// ---- OpenSearch, suggestions, stylesheet ----------------------------------------------

fn template_attrs(xml: &str) -> Vec<(String, String)> {
    use quick_xml::Reader;
    use quick_xml::XmlVersion;
    use quick_xml::events::Event;
    let mut reader = Reader::from_str(xml);
    let mut urls = Vec::new();
    loop {
        match reader.read_event().expect("well-formed XML") {
            Event::Eof => break,
            Event::Start(t) | Event::Empty(t) if t.name().as_ref() == "Url" => {
                let attr = |name: &str| {
                    t.try_get_attribute(name)
                        .unwrap()
                        .map(|a| {
                            a.normalized_value(XmlVersion::Implicit1_0)
                                .unwrap()
                                .into_owned()
                        })
                        .unwrap()
                };
                urls.push((attr("type"), attr("template")));
            }
            _ => {}
        }
    }
    urls
}

#[tokio::test]
async fn opensearch_xml_has_templates() {
    let e = env().await;
    let resp = e.get("/opensearch.xml").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header(&resp, "content-type"),
        "application/opensearchdescription+xml"
    );
    let xml = text(resp).await;
    assert!(xml.contains(r#"template="http://127.0.0.1:47615/search?q={searchTerms}""#));
    assert!(xml.contains(r#"template="http://127.0.0.1:47615/suggest?q={searchTerms}""#));
    assert_eq!(
        template_attrs(&xml),
        [
            (
                "text/html".to_owned(),
                "http://127.0.0.1:47615/search?q={searchTerms}".to_owned()
            ),
            (
                "application/x-suggestions+json".to_owned(),
                "http://127.0.0.1:47615/suggest?q={searchTerms}".to_owned()
            ),
        ]
    );
}

#[tokio::test]
async fn opensearch_port_comes_from_the_server_state() {
    let e = env_with(
        Opts {
            port: 51234,
            ..Opts::default()
        },
        &[],
    )
    .await;
    let r = Request::builder()
        .uri("/opensearch.xml")
        .header("host", "127.0.0.1:51234")
        .body(Body::empty())
        .unwrap();
    let xml = text(e.send(r).await).await;
    assert!(
        xml.contains("http://127.0.0.1:51234/search?q={searchTerms}"),
        "{xml}"
    );
    assert!(!xml.contains("47615"));
    template_attrs(&xml);
}

#[tokio::test]
async fn pages_advertise_the_search_engine() {
    let e = env().await;
    for uri in ["/", "/search?q=x"] {
        let html = text(e.get(uri).await).await;
        assert!(
            html.contains(r#"<link rel="search" type="application/opensearchdescription+xml" title="Furrowly" href="/opensearch.xml">"#),
            "{uri}"
        );
        assert!(html.contains(r#"<link rel="stylesheet" href="/static/style.css">"#));
        assert!(html.contains(r#"<meta name="referrer" content="same-origin">"#));
    }
}

#[tokio::test]
async fn suggest_returns_opensearch_json() {
    let e = env().await;
    for q in ["ruby", "rust", "python"] {
        e.engine.record_search(q, Mode::Hybrid).await.unwrap();
    }
    let resp = e.get("/suggest?q=ru").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header(&resp, "content-type"),
        "application/x-suggestions+json"
    );
    let v: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(v, serde_json::json!(["ru", ["rust", "ruby"]]));
    let v: serde_json::Value =
        serde_json::from_str(&text(e.get("/suggest?q=zz").await).await).unwrap();
    assert_eq!(v, serde_json::json!(["zz", []]));
    for q in ["", "%20"] {
        let v: serde_json::Value =
            serde_json::from_str(&text(e.get(&format!("/suggest?q={q}")).await).await).unwrap();
        assert_eq!(
            v[1],
            serde_json::json!([]),
            "no history dump for an empty prefix"
        );
    }
    assert_eq!(e.live_calls().await, 0, "suggestions never search");
    assert_eq!(e.site_calls().await, 0);
}

#[tokio::test]
async fn suggest_is_valid_json_for_hostile_history() {
    let e = env().await;
    let queries = [
        "q\" ],[\"x",
        "<script>alert(1)</script>",
        "back\\slash",
        "tab\there",
        "\u{2028}line sep",
        "emoji 🦀",
    ];
    for q in queries {
        e.engine.record_search(q, Mode::Hybrid).await.unwrap();
    }
    for (prefix, want) in [
        ("q\"", queries[0]),
        ("<scr", queries[1]),
        ("back", queries[2]),
        ("tab", "tab here"),
        ("emoji", queries[5]),
    ] {
        let uri = format!("/suggest?q={}", urlencode(prefix));
        let resp = e.get(&uri).await;
        let body = text(resp).await;
        let v: serde_json::Value = serde_json::from_str(&body).expect(&body);
        assert_eq!(v, serde_json::json!([prefix, [want]]), "{body}");
    }
    let resp = e.get(&format!("/suggest?q={}", "a".repeat(513))).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn suggest_returns_at_most_eight() {
    let e = env().await;
    for i in 0..12 {
        e.engine
            .record_search(&format!("rust {i}"), Mode::Hybrid)
            .await
            .unwrap();
    }
    let v: serde_json::Value =
        serde_json::from_str(&text(e.get("/suggest?q=rust").await).await).unwrap();
    assert_eq!(v[1].as_array().unwrap().len(), 8);
}

#[tokio::test]
async fn stylesheet_is_served_and_pages_stay_inert() {
    let e = env().await;
    let resp = e.get("/static/style.css").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(header(&resp, "content-type").starts_with("text/css"));
    assert!(header(&resp, "content-security-policy").contains("style-src 'self'"));
    let css = text(resp).await;
    assert!(css.contains("prefers-color-scheme: dark"));
    assert!(
        !css.contains("@import") && !css.contains("url("),
        "no outside loads"
    );
    // Every page response carries the CSP and the other security headers.
    for uri in [
        "/",
        "/search?q=x",
        "/read?url=https%3A%2F%2Fa.example%2F",
        "/opensearch.xml",
    ] {
        let resp = e.get(uri).await;
        let csp = header(&resp, "content-security-policy");
        assert!(
            csp.starts_with("default-src 'none'; style-src 'self'; form-action 'self'"),
            "{uri}"
        );
        assert_eq!(header(&resp, "x-content-type-options"), "nosniff");
        assert_eq!(header(&resp, "cache-control"), "no-store");
    }
}

#[tokio::test]
async fn page_routes_need_no_token_but_keep_host_and_origin() {
    let e = env().await;
    let r = get("/search?q=x")
        .header("host", "evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(e.send(r).await.status(), StatusCode::MISDIRECTED_REQUEST);
    let r = get("/search?q=x")
        .header("origin", "https://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(e.send(r).await.status(), StatusCode::FORBIDDEN);
    // The API under the same family stays closed.
    assert_eq!(
        e.get("/api/v1/tools").await.status(),
        StatusCode::UNAUTHORIZED
    );
}

/// Percent-encodes everything but unreserved characters.
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---- review fixes -------------------------------------------------------------------

#[tokio::test]
async fn results_never_link_into_this_server() {
    let e = env_with(
        Opts::default(),
        &[
            link("http://127.0.0.1:47615/search?q=x", "Own search", "s"),
            link("http://localhost:47615/read?url=y", "Own reader", "s"),
            link("http://[::1]:47615/", "Own v6", "s"),
            link("https://external.example/page", "External", "s"),
            link("http://127.0.0.1:47616/other", "Other port", "s"),
        ],
    )
    .await;
    let html = text(e.get("/search?q=x&mode=live").await).await;
    let all = hrefs(&html);
    for own in ["127.0.0.1:47615", "localhost:47615", "[::1]:47615"] {
        assert!(
            !all.iter()
                .any(|h| h.contains(own) && !h.starts_with("/search")),
            "{own}: {all:?}"
        );
        assert!(
            !html.contains(&format!("value=\"http://{own}")),
            "no vote form for {own}"
        );
    }
    // The text is there; the link is not.
    for title in ["Own search", "Own reader", "Own v6"] {
        assert!(html.contains(title), "{title}");
        assert!(
            !html.contains(&format!(">{title}</a>")),
            "{title} is not a link"
        );
    }
    assert!(
        html.contains("http://127.0.0.1:47615/search?q=x"),
        "the address is shown"
    );
    assert!(html.contains(">External</a>") && html.contains(">Other port</a>"));
    assert!(all.contains(&"https://external.example/page".to_owned()));
}

#[tokio::test]
async fn reader_links_into_this_server_are_text() {
    let e = env().await;
    e.index("/links").await;
    let md = e
        .engine
        .cached_page(&e.url("/links"))
        .await
        .unwrap()
        .unwrap()
        .markdown;
    assert!(
        md.contains("localhost:47615/read?url=y"),
        "fixture keeps the link: {md}"
    );
    let html = text(
        e.get(&format!("/read?url={}", urlencode(&e.url("/links"))))
            .await,
    )
    .await;
    let body = &html[html.find(r#"<div class="body" dir="auto">"#).unwrap()..];
    let all = hrefs(body);
    assert_eq!(all, ["https://external.example/z"], "{body}");
    assert!(
        body.contains("own page") && body.contains("own search"),
        "text stays: {body}"
    );
    assert_eq!(body.matches("<a ").count(), 1);
}

#[tokio::test]
async fn pages_send_a_same_origin_referrer_policy() {
    let e = env_with(Opts::default(), &[link("https://a.example/", "A", "s")]).await;
    e.index("/doc").await;
    let cross = |uri: &str| {
        get(uri)
            .header("sec-fetch-site", "cross-site")
            .body(Body::empty())
            .unwrap()
    };
    let doc = format!("/read?url={}", urlencode(&e.url("/doc")));
    let missing = format!("/read?url={}", urlencode(&e.url("/nothing")));
    for (what, resp) in [
        ("home", e.get("/").await),
        ("results", e.get("/search?q=x").await),
        ("empty search", e.get("/search?q=").await),
        (
            "search 400",
            e.get(&format!("/search?q={}", "a".repeat(600))).await,
        ),
        ("confirm", e.send(cross("/search?q=x")).await),
        ("reader", e.get(&doc).await),
        ("not cached", e.get(&missing).await),
        ("read 400", e.get("/read").await),
    ] {
        assert!(
            header(&resp, "content-type").starts_with("text/html"),
            "{what}"
        );
        assert_eq!(header(&resp, "referrer-policy"), "same-origin", "{what}");
    }
    let body = format!("url={}", urlencode(&e.url("/doc")));
    let refused = e
        .send(with(
            form("/read", "url=javascript%3Aalert(1)"),
            "url=javascript%3Aalert(1)",
        ))
        .await;
    assert_eq!(
        header(&refused, "referrer-policy"),
        "same-origin",
        "POST /read error page"
    );
    // Everything that is not an HTML page keeps no-referrer.
    let redirect = e.send(with(form("/read", &body), &body)).await;
    assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
    let plain_error = e
        .send(with(form("/read", &body).header("origin", "null"), &body))
        .await;
    for (what, resp) in [
        ("css", e.get("/static/style.css").await),
        ("opensearch", e.get("/opensearch.xml").await),
        ("suggest", e.get("/suggest?q=x").await),
        ("redirect", redirect),
        ("plain error", plain_error),
        ("ping", e.get("/api/v1/ping").await),
        ("api 401", e.get("/api/v1/tools").await),
        ("unknown route", e.get("/nothing").await),
    ] {
        assert_eq!(header(&resp, "referrer-policy"), "no-referrer", "{what}");
    }
}

#[tokio::test]
async fn read_confirmation_shows_the_address_in_full() {
    let e = env().await;
    let url = format!("https://a.example/{}", "p".repeat(400));
    let uri = format!("/read?url={}", urlencode(&url));
    let r = get(&uri)
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let html = text(e.send(r).await).await;
    assert!(html.contains(&url), "400 characters are shown whole");
    let url = format!("https://a.example/{}", "p".repeat(600));
    let r = get(&format!("/read?url={}", urlencode(&url)))
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let html = text(e.send(r).await).await;
    assert!(html.contains(&url[..512]) && !html.contains(&url[..513]));
    assert!(html.contains('…'));
}
