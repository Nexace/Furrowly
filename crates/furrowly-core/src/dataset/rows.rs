//! Row candidates from pages, key normalization and merging into one table.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::structured::Layer;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CellSource {
    pub url: Url,
    pub layer: Layer,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowCandidate {
    pub values: Map<String, Value>,
    pub sources: BTreeMap<String, CellSource>,
}

/// One page's result: the job item result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageRows {
    pub url: Url,
    pub list_page: bool,
    pub rows: Vec<RowCandidate>,
    pub links: Vec<Url>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    /// Normalized key; not part of the exported shape (the key field is in `values`).
    #[serde(skip)]
    pub key: String,
    pub values: Map<String, Value>,
    pub sources: BTreeMap<String, CellSource>,
    pub conflicts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Dataset {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
    pub dropped_without_key: usize,
}

/// Dedup key. Strings: NFKC, lowercase, whitespace collapsed, punctuation other than inner
/// `.`, `@`, `-` removed; an http(s) URL becomes host (no `www.`) plus path (no trailing `/`).
pub fn normalize_key(v: &Value) -> Option<String> {
    let key = match v {
        Value::String(s) => normalize_str(s),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!key.is_empty()).then_some(key)
}

fn normalize_str(s: &str) -> String {
    let s = s.trim();
    if let Ok(u) = Url::parse(s)
        && matches!(u.scheme(), "http" | "https")
        && let Some(host) = u.host_str()
    {
        let host = host.strip_prefix("www.").unwrap_or(host);
        return format!("{host}{}", u.path().trim_end_matches('/')).to_lowercase();
    }
    let chars: Vec<char> = s.nfkc().flat_map(char::to_lowercase).collect();
    let kept: String = chars
        .iter()
        .enumerate()
        .filter(|&(i, &c)| {
            c.is_alphanumeric()
                || c.is_whitespace()
                || (matches!(c, '.' | '@' | '-')
                    && i > 0
                    && chars[i - 1].is_alphanumeric()
                    && chars.get(i + 1).is_some_and(|n| n.is_alphanumeric()))
        })
        .map(|(_, &c)| c)
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.trim().to_lowercase() == b.trim().to_lowercase(),
        _ => a == b,
    }
}

/// Rows in first-seen order. Merging fills empty cells only (first source wins); a different
/// non-empty value adds the field to `conflicts` once. New keys stop at `max_rows`; later
/// candidates for rows already kept still merge.
pub fn assemble(pages: &[PageRows], key: &str, columns: &[String], max_rows: usize) -> Dataset {
    let mut rows: Vec<Row> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut dropped = 0;
    for cand in pages.iter().flat_map(|p| &p.rows) {
        let Some(k) = cand.values.get(key).and_then(normalize_key) else {
            dropped += 1;
            continue;
        };
        let at = match index.get(&k) {
            Some(&i) => i,
            None if rows.len() >= max_rows => continue,
            None => {
                rows.push(Row {
                    key: k.clone(),
                    values: Map::new(),
                    sources: BTreeMap::new(),
                    conflicts: Vec::new(),
                });
                index.insert(k, rows.len() - 1);
                rows.len() - 1
            }
        };
        let row = &mut rows[at];
        // The key always merges, even when the caller left it out of `columns`.
        let key_extra = (!columns.iter().any(|c| c == key)).then(|| key.to_owned());
        for col in columns.iter().chain(key_extra.as_ref()) {
            let Some(v) = cand.values.get(col).filter(|v| !is_empty(v)) else {
                continue;
            };
            match row.values.get(col) {
                None => {
                    row.values.insert(col.clone(), v.clone());
                    if let Some(src) = cand.sources.get(col) {
                        row.sources.insert(col.clone(), src.clone());
                    }
                }
                Some(old) if col != key && !same(old, v) && !row.conflicts.contains(col) => {
                    row.conflicts.push(col.clone());
                }
                Some(_) => {}
            }
        }
    }
    Dataset {
        columns: columns.to_vec(),
        rows,
        dropped_without_key: dropped,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DatasetError, DatasetSpec};
    use super::*;
    use serde_json::json;

    fn spec(extra: Value) -> Result<DatasetSpec, serde_json::Error> {
        let mut v = json!({
            "description": "AI startups",
            "schema": {"type":"object","properties":{
                "name":{"type":"string"},"url":{"type":"string"},"employees":{"type":"integer"}}},
            "key": "name"
        });
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v)
    }

    fn invalid_msg(r: Result<DatasetSpec, DatasetError>) -> String {
        match r {
            Err(DatasetError::Invalid(m)) => m,
            Ok(_) => panic!("expected refusal"),
        }
    }

    #[test]
    fn spec_refuses_over_caps() {
        let s = spec(json!({"max_fetches": 50_000})).unwrap();
        assert_eq!(
            invalid_msg(s.validated()),
            "max_fetches must be at most 2000"
        );
        let s = spec(json!({"max_rows": 0})).unwrap();
        assert_eq!(invalid_msg(s.validated()), "max_rows must be at least 1");
        let s = spec(json!({"max_seconds": 3601})).unwrap();
        assert_eq!(
            invalid_msg(s.validated()),
            "max_seconds must be at most 3600"
        );
        let s = spec(json!({"queries": ["a","b","c","d","e","f"]})).unwrap();
        assert!(invalid_msg(s.validated()).contains("queries"));
        let s = spec(json!({"seed_urls": ["https://user:pw@example.com/"]})).unwrap();
        assert!(invalid_msg(s.validated()).contains("seed_urls[0]"));
        let s = spec(json!({"seed_urls": ["ftp://example.com/"]})).unwrap();
        assert!(s.validated().is_err());
        let long = format!("https://example.com/{}", "a".repeat(2_048));
        let s = spec(json!({"seed_urls": [long]})).unwrap();
        assert!(s.validated().is_err());
        let s = spec(json!({"seed_urls": [
            "https://Example.com/a#x", "https://example.com/a?utm_source=z", "https://example.com/b"]}))
        .unwrap();
        assert_eq!(
            s.validated().unwrap().seed_urls,
            ["https://example.com/a", "https://example.com/b"]
        );
        // defaults filled, render defaults to never
        let ok = spec(json!({})).unwrap().validated().unwrap();
        assert_eq!(
            (ok.max_rows, ok.max_fetches, ok.max_seconds),
            (Some(100), Some(200), Some(900))
        );
        assert_eq!(ok.render, crate::scrape::RenderMode::Never);
        assert!(ok.follow_links && !ok.use_llm);
    }

    #[test]
    fn key_must_be_top_level_string() {
        assert!(
            spec(json!({"key": "employees"}))
                .unwrap()
                .validated()
                .is_err()
        );
        assert!(
            spec(json!({"key": "missing"}))
                .unwrap()
                .validated()
                .is_err()
        );
        let nested = json!({"schema": {"type":"object","properties":{
            "org":{"type":"object","properties":{"name":{"type":"string"}}}}}, "key": "org.name"});
        assert!(spec(nested).unwrap().validated().is_err());
        let many: Map<String, Value> = (0..31)
            .map(|i| (format!("f{i}"), json!({"type":"string"})))
            .collect();
        let s = spec(json!({"schema": {"type":"object","properties": many}, "key": "f0"}));
        assert!(invalid_msg(s.unwrap().validated()).contains("top-level"));
        assert!(spec(json!({})).unwrap().validated().is_ok());
    }

    #[test]
    fn empty_queries_use_description() {
        let ok = spec(json!({})).unwrap().validated().unwrap();
        assert_eq!(ok.queries, vec!["AI startups".to_owned()]);
    }

    #[test]
    fn normalize_key_cases() {
        let s = |t: &str| normalize_key(&json!(t));
        assert_eq!(s("  ACME, Inc. ").as_deref(), Some("acme inc"));
        assert_eq!(s("https://www.Acme.io/").as_deref(), Some("acme.io"));
        assert_eq!(s("https://acme.io/team/").as_deref(), Some("acme.io/team"));
        assert_eq!(s("a.b@c-d.io").as_deref(), Some("a.b@c-d.io"));
        assert_eq!(s("ＡＣＭＥ").as_deref(), Some("acme"));
        assert_eq!(s(""), None);
        assert_eq!(s("  ,, "), None);
        assert_eq!(normalize_key(&json!(42)).as_deref(), Some("42"));
        assert_eq!(normalize_key(&json!(null)), None);
        assert_eq!(normalize_key(&json!(["x"])), None);
    }

    fn page(u: &str, rows: Vec<Vec<(&str, Value)>>) -> PageRows {
        let url = Url::parse(u).unwrap();
        let rows = rows
            .into_iter()
            .map(|cells| RowCandidate {
                sources: cells
                    .iter()
                    .map(|(k, _)| {
                        (
                            (*k).to_owned(),
                            CellSource {
                                url: url.clone(),
                                layer: Layer::JsonLd,
                            },
                        )
                    })
                    .collect(),
                values: cells.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            })
            .collect();
        PageRows {
            url,
            list_page: true,
            rows,
            links: vec![],
        }
    }

    fn cols() -> Vec<String> {
        ["name", "url", "city"].map(String::from).to_vec()
    }

    #[test]
    fn assemble_dedupes_and_merges_with_provenance() {
        let a = page(
            "https://a.example/",
            vec![vec![("name", json!("Acme")), ("url", json!(""))]],
        );
        let b = page(
            "https://b.example/",
            vec![vec![
                ("name", json!("ACME, ")),
                ("url", json!("https://acme.io")),
            ]],
        );
        let ds = assemble(&[a, b], "name", &cols(), 100);
        assert_eq!(ds.rows.len(), 1);
        let row = &ds.rows[0];
        assert_eq!(row.values["url"], json!("https://acme.io"));
        assert_eq!(row.sources["name"].url.as_str(), "https://a.example/");
        assert_eq!(row.sources["url"].url.as_str(), "https://b.example/");
        assert!(row.conflicts.is_empty());
    }

    #[test]
    fn conflicts_listed() {
        let a = page(
            "https://a.example/",
            vec![vec![("name", json!("Acme")), ("city", json!("Berlin"))]],
        );
        let b = page(
            "https://b.example/",
            vec![vec![("name", json!("Acme")), ("city", json!("Munich"))]],
        );
        let c = page(
            "https://c.example/",
            vec![vec![("name", json!("Acme")), ("city", json!("Hamburg"))]],
        );
        let ds = assemble(&[a, b, c], "name", &cols(), 100);
        assert_eq!(ds.rows[0].conflicts, vec!["city".to_owned()]);
        assert_eq!(ds.rows[0].values["city"], json!("Berlin"));
        assert_eq!(
            ds.rows[0].sources["city"].url.as_str(),
            "https://a.example/"
        );
    }

    #[test]
    fn rows_capped() {
        let cands = (0..150)
            .map(|i| vec![("name", json!(format!("Co {i}")))])
            .collect();
        let p = page("https://a.example/", cands);
        let none = page("https://b.example/", vec![vec![("city", json!("x"))]]);
        let ds = assemble(&[p, none], "name", &cols(), 100);
        assert_eq!(ds.rows.len(), 100);
        assert_eq!(ds.rows[0].values["name"], json!("Co 0"));
        assert_eq!(ds.dropped_without_key, 1);
    }

    #[test]
    fn key_merges_even_when_not_a_column() {
        let a = page(
            "https://a.example/",
            vec![vec![("name", json!("Acme")), ("city", json!("Berlin"))]],
        );
        let b = page(
            "https://b.example/",
            vec![vec![("name", json!("ACME")), ("city", json!("Berlin"))]],
        );
        let ds = assemble(&[a, b], "name", &["city".to_owned()], 100);
        assert_eq!(ds.rows.len(), 1);
        assert_eq!(ds.rows[0].values["name"], json!("Acme"));
        assert!(ds.rows[0].conflicts.is_empty());
    }
}
