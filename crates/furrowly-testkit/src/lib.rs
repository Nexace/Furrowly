//! Shared test helpers. [`mount_searxng`] stands in for a live search provider: a SearXNG JSON
//! API on a wiremock server, which tests configure as
//! `ProviderConfig::Searxng { base_url: server.uri() }`.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// One live result: URL, title and snippet.
pub type Hit = (&'static str, &'static str, &'static str);

/// Ten live results for "rust", in rank order.
pub const RUST_RESULTS: &[Hit] = &[
    (
        "https://rust-lang.org/",
        "Rust Programming Language",
        "A language empowering everyone to build reliable and efficient software.",
    ),
    (
        "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        "Rust (programming language) - Wikipedia",
        "Rust is a general-purpose programming language that emphasizes performance.",
    ),
    (
        "https://rust-lang.org/tools/install/",
        "Install Rust - Rust Programming Language",
        "A language empowering everyone to build reliable and efficient software.",
    ),
    (
        "https://doc.rust-lang.org/book/",
        "The Rust Programming Language",
        "The Rust Programming Language book.",
    ),
    (
        "https://www.w3schools.com/rust/",
        "Rust Tutorial - W3Schools",
        "Rust is a popular programming language.",
    ),
    (
        "https://www.geeksforgeeks.org/rust/introduction-to-rust-programming-language/",
        "Introduction to Rust Programming Language - GeeksforGeeks",
        "An introduction to the Rust programming language.",
    ),
    (
        "https://doc.rust-lang.org/rust-by-example/",
        "Introduction - Rust By Example",
        "Rust by Example is a collection of runnable examples.",
    ),
    (
        "https://www.w3schools.com/rust/rust_intro.php",
        "Introduction to Rust - W3Schools",
        "What is Rust? Rust is a modern programming language.",
    ),
    (
        "https://rust-book.cs.brown.edu/title-page.html",
        "The Rust Programming Language - Brown University",
        "The Rust book with experimental modifications.",
    ),
    (
        "https://learningrust.org/lessons/01-introduction",
        "What Is Rust? Beginner Guide",
        "Rust is a systems programming language that focuses on safety.",
    ),
];

/// A SearXNG `format=json` body listing `hits` as (URL, title, snippet).
pub fn searxng_body<S: AsRef<str>>(hits: &[(S, S, S)]) -> String {
    let results: Vec<_> = hits
        .iter()
        .map(|(url, title, content)| {
            serde_json::json!({
                "url": url.as_ref(),
                "title": title.as_ref(),
                "content": content.as_ref(),
            })
        })
        .collect();
    serde_json::json!({ "results": results }).to_string()
}

/// A 200 response carrying [`searxng_body`].
pub fn searxng_response<S: AsRef<str>>(hits: &[(S, S, S)]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(searxng_body(hits), "application/json")
}

/// `urls` as hits titled "Result {i}" with snippet "Snippet {i}".
pub fn numbered_hits(urls: &[String]) -> Vec<(String, String, String)> {
    urls.iter()
        .enumerate()
        .map(|(i, url)| (url.clone(), format!("Result {i}"), format!("Snippet {i}")))
        .collect()
}

/// Answers every `GET /search` on `server` with `hits`.
pub async fn mount_searxng<S: AsRef<str>>(server: &MockServer, hits: &[(S, S, S)]) {
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(searxng_response(hits))
        .mount(server)
        .await;
}
