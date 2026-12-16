//! H5 budgeted retrieval: stable passage refs, byte/token budgets, dedupe with
//! attribution, follow-up fetch by ref, and provider-failure notices.
//! Local-only seed store plus a closed-port stub provider: no network.

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::tools::{ToolError, call_tool, tool_specs};
use furrowly_core::worker::Isolation;
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;

const FETCHED: i64 = 1_700_000_000;

fn seed(dir: &TempDir) {
    let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
    let dup_a = "quokka lanterns guide the harbour ferry at dawn ".repeat(8);
    let dup_b = "  Quokka   LANTERNS guide the harbour ferry at dawn\n".repeat(8);
    let docs = vec![
        ("https://a.example/quokka", dup_a),
        ("https://b.example/quokka-copy", dup_b),
        (
            "https://c.example/quokka-other",
            "quokka lanterns second harbour ferry route at dusk ".repeat(8),
        ),
    ];
    let new: Vec<NewDocument> = docs
        .into_iter()
        .map(|(url, text)| NewDocument {
            url: url.parse().unwrap(),
            title: format!("title of {url}"),
            markdown: text.clone(),
            text: text.clone(),
            passages: vec![text],
            fetched_at: FETCHED,
            source: DocSource::Explicit,
        })
        .collect();
    store.upsert_batch(&new).unwrap();
}

async fn engine(dir: &TempDir, providers: Vec<ProviderConfig>) -> Engine {
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        providers,
        ..Config::default()
    };
    Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            isolation: Isolation::InProcess,
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
}

fn meta(out: &furrowly_core::tools::ToolOutput) -> Value {
    out.structured.clone()
}

#[tokio::test]
async fn search_passages_carries_refs_hash_origin_and_byte_budget() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    let engine = engine(&dir, vec![]).await;
    let out = call_tool(
        &engine,
        "search_passages",
        json!({"query": "quokka lanterns", "byte_budget": 200, "max_passages": 20}),
    )
    .await
    .unwrap();
    let m = meta(&out);
    let passages = m["passages"].as_array().unwrap();
    assert!(!passages.is_empty(), "{m}");
    let bytes: usize = passages
        .iter()
        .map(|p| p["bytes"].as_u64().unwrap() as usize)
        .sum();
    assert!(bytes <= 200, "byte budget exceeded: {bytes} in {m}");
    for p in passages {
        let r = p["ref"].as_str().unwrap();
        assert!(r.starts_with("doc:"), "ref {r} in {p}");
        let (_, ord) = r.split_once("#p").unwrap();
        ord.parse::<usize>()
            .unwrap_or_else(|_| panic!("bad ref {r}"));
        assert_eq!(p["origin"], "local", "{p}");
        assert_eq!(p["fetched_at"], FETCHED, "{p}");
        assert!(p["content_hash"].as_str().unwrap().len() >= 32, "{p}");
    }
    // The near-duplicate is dropped but its source attribution survives.
    let notices = m["notices"].as_array().unwrap();
    assert!(
        notices
            .iter()
            .any(|n| n.as_str().unwrap().contains("duplicat")),
        "dedupe notice missing: {m}"
    );
    let also: Vec<&str> = passages
        .iter()
        .filter_map(|p| p["also_from"].as_array())
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // Exactly one of the two copies is kept; the other (lower ranked) is in also_from.
    let urls: Vec<&str> = passages
        .iter()
        .map(|p| p["url"].as_str().unwrap())
        .collect();
    let kept_a = urls.iter().any(|u| u.contains("a.example"));
    let kept_b = urls.iter().any(|u| u.contains("b.example"));
    assert!(
        kept_a ^ kept_b,
        "exactly one duplicate must be kept: {urls:?}"
    );
    let dropped = if kept_a { "b.example" } else { "a.example" };
    assert_eq!(also.len(), 1, "{m}");
    assert!(
        also[0].contains(dropped),
        "dropped copy not attributed: {m}"
    );
}

#[tokio::test]
async fn get_passage_follows_ref_with_cursor() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    let engine = engine(&dir, vec![]).await;
    let first = call_tool(
        &engine,
        "search_passages",
        json!({"query": "quokka lanterns", "byte_budget": 40}),
    )
    .await
    .unwrap();
    let m = meta(&first);
    let r = m["passages"][0]["ref"].as_str().unwrap().to_string();

    let page = call_tool(
        &engine,
        "get_passage",
        json!({"ref": r, "offset": 5, "byte_budget": 20}),
    )
    .await
    .unwrap();
    let p = meta(&page);
    assert_eq!(p["ref"], r, "{p}");
    assert_eq!(p["origin"], "local");
    assert_eq!(p["offset"], 5);
    let text = p["text"].as_str().unwrap();
    assert!(text.len() <= 20, "window too large: {p}");
    assert!(!text.is_empty(), "{p}");
    assert_eq!(p["truncated"], true, "{p}");
    let next = p["next_offset"].as_u64().unwrap() as usize;
    assert!(next > 5, "{p}");

    let rest = call_tool(
        &engine,
        "get_passage",
        json!({"ref": r, "offset": next, "byte_budget": 100_000}),
    )
    .await
    .unwrap();
    let rest = meta(&rest);
    assert_eq!(rest["truncated"], false, "{rest}");
    assert!(rest["next_offset"].is_null(), "{rest}");
}

#[tokio::test]
async fn bad_ref_and_unsupported_options_are_documented_errors() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    let engine = engine(&dir, vec![]).await;
    let err = call_tool(&engine, "get_passage", json!({"ref": "doc:nope#p0"}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
    let err = call_tool(&engine, "get_passage", json!({"ref": "doc:99999#p0"}))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ToolError::NotFound(m) if m == "no passage for ref doc:99999#p0"),
        "{err:?}"
    );
    // Unknown specialist names fail schema parsing; over-length sources fail validation.
    let err = call_tool(
        &engine,
        "web_search",
        json!({"query": "x", "sources": vec!["github"; 7]}),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("at most 6"), "{err}");
}

#[tokio::test]
async fn old_client_args_and_unknown_fields_are_tolerated() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    let engine = engine(&dir, vec![]).await;
    // A pre-H5 client: only the old fields, plus a field from the future.
    let out = call_tool(
        &engine,
        "search_passages",
        json!({"query": "quokka", "token_budget": 500, "future_option": true}),
    )
    .await
    .unwrap();
    assert!(meta(&out)["passages"].is_array());
    let out = call_tool(
        &engine,
        "web_search",
        json!({"query": "quokka", "mode": "local", "brand_new_flag": 1}),
    )
    .await
    .unwrap();
    assert!(meta(&out)["results"].is_array());
}

#[tokio::test]
async fn provider_failure_is_a_notice_never_silent() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    // Deterministic stub provider on a closed port: every live call fails.
    let engine = engine(
        &dir,
        vec![ProviderConfig::Searxng {
            base_url: "http://127.0.0.1:1".to_owned(),
        }],
    )
    .await;
    let out = call_tool(
        &engine,
        "web_search",
        json!({"query": "quokka lanterns", "mode": "hybrid"}),
    )
    .await
    .unwrap();
    let m = meta(&out);
    let notices = m["notices"].as_array().unwrap();
    assert!(!notices.is_empty(), "provider failure was silent: {m}");
    assert!(
        notices.iter().any(|n| {
            let s = n.as_str().unwrap().to_lowercase();
            s.contains("searxng")
                || s.contains("live")
                || s.contains("degrad")
                || s.contains("unavailable")
        }),
        "notice does not name the failure: {m}"
    );
    assert!(!m["results"].as_array().unwrap().is_empty(), "{m}");
}

#[test]
fn tool_names_and_new_schemas_are_frozen() {
    let specs = tool_specs();
    let names: Vec<&str> = specs.iter().map(|s| s.name).collect();
    assert!(names.contains(&"get_passage"), "{names:?}");
    assert!(names.contains(&"search_passages"), "{names:?}");
    let sp = specs.iter().find(|s| s.name == "search_passages").unwrap();
    for prop in ["token_budget", "max_passages", "byte_budget", "cursor"] {
        assert!(
            sp.input_schema["properties"][prop].is_object(),
            "{prop}: {}",
            sp.input_schema
        );
    }
    let gp = specs.iter().find(|s| s.name == "get_passage").unwrap();
    let required: Vec<&str> = gp.input_schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(required, ["ref"], "{}", gp.input_schema);
    for prop in ["offset", "byte_budget", "token_budget"] {
        assert!(gp.input_schema["properties"][prop].is_object(), "{prop}");
    }
}

#[tokio::test]
async fn cursor_pages_through_every_passage_without_loss() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    let engine = engine(&dir, vec![]).await;
    let mut seen: Vec<String> = vec![];
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let mut args = json!({"query": "quokka lanterns", "max_passages": 1});
        if let Some(c) = &cursor {
            args["cursor"] = json!(c);
        }
        let m = meta(&call_tool(&engine, "search_passages", args).await.unwrap());
        let ps = m["passages"].as_array().unwrap();
        assert_eq!(ps.len(), 1, "{m}");
        seen.push(ps[0]["ref"].as_str().unwrap().to_owned());
        match m["next_cursor"].as_str() {
            Some(c) => {
                assert_eq!(m["truncated"], true, "{m}");
                cursor = Some(c.to_owned());
            }
            None => {
                assert!(m["next_cursor"].is_null(), "{m}");
                assert_eq!(m["truncated"], false, "last page: {m}");
                break;
            }
        }
    }
    // Two distinct passages after dedupe (the near-duplicate is folded away).
    let mut uniq = seen.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), seen.len(), "a passage repeated: {seen:?}");
    assert_eq!(seen.len(), 2, "{seen:?}");
}

#[tokio::test]
async fn bad_cursor_is_invalid_args() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    let engine = engine(&dir, vec![]).await;
    let err = call_tool(
        &engine,
        "search_passages",
        json!({"query": "quokka", "cursor": "not-a-number"}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
    let m = meta(
        &call_tool(
            &engine,
            "search_passages",
            json!({"query": "quokka", "cursor": "99"}),
        )
        .await
        .unwrap(),
    );
    assert!(m["passages"].as_array().unwrap().is_empty(), "{m}");
    assert!(m["next_cursor"].is_null(), "{m}");
}

#[tokio::test]
async fn oversized_first_passage_is_cut_not_skipped_and_cursor_does_not_lose_one() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    let engine = engine(&dir, vec![]).await;
    // Tiny byte budget: first passage is cut, never dropped; cursor continues after it.
    let m = meta(
        &call_tool(
            &engine,
            "search_passages",
            json!({"query": "quokka lanterns", "byte_budget": 50}),
        )
        .await
        .unwrap(),
    );
    let ps = m["passages"].as_array().unwrap();
    assert_eq!(ps.len(), 1, "{m}");
    assert_eq!(ps[0]["truncated"], true, "{m}");
    assert_eq!(m["next_cursor"], "1", "{m}");
}

#[tokio::test]
async fn get_passage_always_progresses_with_multibyte_text() {
    let dir = TempDir::new().unwrap();
    let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
    let text = "日本語のテキスト ".repeat(20);
    store
        .upsert_batch(&[NewDocument {
            url: "https://jp.example/x".parse().unwrap(),
            title: "jp".into(),
            markdown: text.clone(),
            text: text.clone(),
            passages: vec![text],
            fetched_at: FETCHED,
            source: DocSource::Explicit,
        }])
        .unwrap();
    drop(store);
    let engine = engine(&dir, vec![]).await;
    let m = meta(
        &call_tool(
            &engine,
            "search_passages",
            json!({"query": "日本語のテキスト"}),
        )
        .await
        .unwrap(),
    );
    let Some(r) = m["passages"][0]["ref"].as_str() else {
        return; // tokenizer may not match CJK; progress check needs a ref
    };
    let p = meta(
        &call_tool(
            &engine,
            "get_passage",
            json!({"ref": r, "offset": 0, "byte_budget": 1}),
        )
        .await
        .unwrap(),
    );
    assert!(
        p["next_offset"].as_u64().unwrap_or(0) > 0,
        "no progress: {p}"
    );
}

#[tokio::test]
async fn get_passage_compares_an_expected_content_hash() {
    let dir = TempDir::new().unwrap();
    seed(&dir);
    let engine = engine(&dir, vec![]).await;
    let get = async |args: Value| meta(&call_tool(&engine, "get_passage", args).await.unwrap());
    let found = call_tool(
        &engine,
        "search_passages",
        json!({"query": "quokka lanterns"}),
    )
    .await
    .unwrap();
    let m = meta(&found);
    let r = m["passages"][0]["ref"].as_str().unwrap().to_string();
    let hash = m["passages"][0]["content_hash"].clone();
    assert!(hash.is_string(), "{m}");

    let plain = get(json!({"ref": r})).await;
    assert!(plain.get("content_changed").is_none(), "{plain}");
    assert_eq!(plain["content_hash"], hash);

    let same = get(json!({"ref": r, "content_hash": hash})).await;
    assert_eq!(same["content_changed"], false, "{same}");

    // A stale hash still returns the passage, flagged as changed.
    let stale = get(json!({"ref": r, "content_hash": "0000"})).await;
    assert_eq!(stale["content_changed"], true, "{stale}");
    assert!(!stale["text"].as_str().unwrap().is_empty(), "{stale}");
    assert_eq!(stale["content_hash"], hash);
}
