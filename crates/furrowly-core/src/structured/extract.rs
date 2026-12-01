//! Extraction orchestrator: per URL, scrape, then three layers fill a caller's schema:
//! (a) structured data, (b) caller selectors (override (a) for their field), (c) an
//! optional LLM for fields still missing. LLM values never replace (a) or (b), carry
//! provenance layer `llm` and are untrusted. Any fill problem degrades to candidate
//! passages, never to the LLM's error text.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

use super::jschema::{ExtractSchema, FieldSpec};
use super::llm::FillRequest;
use super::mapping::{Fill, apply_selectors, is_filled, map_structured, read_all};
use super::{Layer, Provenance};
use crate::chunk::chunk;
use crate::engine::{Engine, EngineError, Mode};
use crate::local::est_tokens;
use crate::map::{MapOptions, SitemapMode};
use crate::scrape::{Formats, RenderMode, ScrapeOptions};
use crate::urlnorm::canonicalize;

pub const MAX_EXTRACT_URLS: usize = 20;
pub const QUERY_EXTRACT_URLS: usize = 5;
const CANDIDATES_PER_FIELD: usize = 3;
const CANDIDATE_TOKEN_BUDGET: usize = 2_000;
/// A prompt-only answer is one object under `result`, within these caps.
const PROMPT_MAX_KEYS: usize = 50;
const PROMPT_MAX_BYTES: usize = 16 * 1024;
const PROMPT_MAX_DEPTH: usize = 4;
/// Links asked of `map_site` for a glob before filtering by path prefix.
const GLOB_MAP_LIMIT: usize = 200;
const FALLBACK_NOTICE: &str = "LLM fill failed; returned candidate passages";
const UNTRUSTED_NOTICE: &str =
    "values with provenance layer llm come from a language model and are untrusted";
const NEEDS_INPUT: &str = "pass a schema, or instructions with an LLM configured (llm.base_url)";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractTargets {
    Urls(Vec<String>),
    Query(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractRequest {
    pub targets: ExtractTargets,
    #[serde(default)]
    pub schema: Option<Value>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub selectors: BTreeMap<String, String>,
    #[serde(default)]
    pub render: RenderMode,
    #[serde(default)]
    pub include_subdomains: bool,
    #[serde(default = "yes")]
    pub use_sitemap: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidatePassage {
    pub field: String,
    pub url: Url,
    pub text: String,
    pub est_tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageExtraction {
    pub url: Url,
    pub data: Map<String, Value>,
    pub provenance: Vec<Provenance>,
    /// Dotted paths no layer filled.
    pub missing: Vec<String>,
    pub candidates: Vec<CandidatePassage>,
    pub error: Option<String>,
    #[serde(default)]
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractResponse {
    pub data: Value,
    pub valid: bool,
    pub errors: Vec<String>,
    pub pages: Vec<PageExtraction>,
    pub notices: Vec<String>,
}

/// Prompt-only extraction has no caller schema: the LLM fills one object field `result`.
fn prompt_schema() -> ExtractSchema {
    ExtractSchema::parse(&json!({"type": "object", "properties": {"result": {
        "type": "object",
        "description": "A JSON object that answers the caller instructions"
    }}}))
    .expect("static schema")
}

impl Engine {
    pub async fn extract(&self, req: &ExtractRequest) -> Result<ExtractResponse, EngineError> {
        let schema = req
            .schema
            .as_ref()
            .map(|v| ExtractSchema::parse(v).map_err(|e| EngineError::Extract(e.to_string())))
            .transpose()?;
        match &schema {
            Some(s) => {
                // Parses every selector, so a bad one fails the call before any fetch.
                let base = Url::parse("https://selectors.invalid/").expect("static URL");
                apply_selectors("", &base, &req.selectors, s, &mut Fill::default(), &base)
                    .map_err(|e| EngineError::Extract(e.to_string()))?;
            }
            None => {
                let prompt = req
                    .instructions
                    .as_deref()
                    .is_some_and(|i| !i.trim().is_empty());
                if !prompt || self.llm_client()?.is_none() || !req.selectors.is_empty() {
                    return Err(EngineError::Extract(NEEDS_INPUT.into()));
                }
            }
        }
        let mut notices = Vec::new();
        let urls = match &req.targets {
            ExtractTargets::Urls(list) => {
                if list.is_empty() || list.len() > MAX_EXTRACT_URLS {
                    return Err(EngineError::Extract(format!(
                        "pass between 1 and {MAX_EXTRACT_URLS} URLs"
                    )));
                }
                self.expand_targets(list, req, &mut notices).await?
            }
            ExtractTargets::Query(q) => {
                let found = self.search(q, Mode::Hybrid, QUERY_EXTRACT_URLS).await?;
                notices.extend(found.notices);
                found
                    .results
                    .into_iter()
                    .take(QUERY_EXTRACT_URLS)
                    .map(|r| r.url.to_string())
                    .collect()
            }
        };
        // shortcut: pages run one after another; fine for <= 20 URLs, parallelize if slow.
        let mut pages = Vec::new();
        for url in &urls {
            pages.push(self.extract_page(url, schema.as_ref(), req).await);
        }
        let (data, valid, errors) = merge_pages(schema.as_ref(), &pages);
        let mut llm_used = false;
        for p in &pages {
            llm_used |= p.provenance.iter().any(|x| x.layer == Layer::Llm);
            for n in &p.notices {
                if !notices.contains(n) {
                    notices.push(n.clone());
                }
            }
        }
        if llm_used {
            notices.push(UNTRUSTED_NOTICE.into());
        }
        Ok(ExtractResponse {
            data,
            valid,
            errors,
            pages,
            notices,
        })
    }

    /// Entries ending in `/*` become the mapped URLs under that path; the total stays
    /// within `MAX_EXTRACT_URLS`.
    async fn expand_targets(
        &self,
        list: &[String],
        req: &ExtractRequest,
        notices: &mut Vec<String>,
    ) -> Result<Vec<String>, EngineError> {
        let mut out: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for entry in list {
            let found = match entry.strip_suffix('*').filter(|s| s.ends_with('/')) {
                None => vec![entry.clone()],
                Some(seed) => {
                    let opts = MapOptions {
                        limit: GLOB_MAP_LIMIT,
                        include_subdomains: req.include_subdomains,
                        sitemap: if req.use_sitemap {
                            SitemapMode::Include
                        } else {
                            SitemapMode::Skip
                        },
                        ..MapOptions::default()
                    };
                    let mapped = self.map_site(seed, &opts).await?;
                    notices.extend(mapped.notices);
                    let prefix = Url::parse(seed)
                        .map(|u| u.path().to_owned())
                        .unwrap_or_default();
                    mapped
                        .links
                        .into_iter()
                        .filter(|l| l.url.path().starts_with(&prefix))
                        .map(|l| l.url.to_string())
                        .collect()
                }
            };
            for u in found {
                if seen.insert(u.clone()) {
                    out.push(u);
                }
            }
        }
        if out.len() > MAX_EXTRACT_URLS {
            out.truncate(MAX_EXTRACT_URLS);
            notices.push(format!("URL list truncated to {MAX_EXTRACT_URLS}"));
        }
        Ok(out)
    }

    /// One URL. `schema: None` means prompt-only (needs `req.instructions` and an LLM).
    /// Failures land in `error`, never as `Err`, so one bad URL does not lose the rest.
    pub async fn extract_page(
        &self,
        url: &str,
        schema: Option<&ExtractSchema>,
        req: &ExtractRequest,
    ) -> PageExtraction {
        let synthetic;
        let (schema, prompt_only) = match schema {
            Some(s) => (s, false),
            None => {
                synthetic = prompt_schema();
                (&synthetic, true)
            }
        };
        let all_paths = || schema.fields().iter().map(|f| f.path.join(".")).collect();
        let mut page = PageExtraction {
            url: canonicalize(url)
                .unwrap_or_else(|_| Url::parse("about:blank").expect("static URL")),
            data: Map::new(),
            provenance: Vec::new(),
            missing: all_paths(),
            candidates: Vec::new(),
            error: None,
            notices: Vec::new(),
        };
        let opts = ScrapeOptions {
            formats: Formats {
                raw_html: true,
                ..Formats::default()
            },
            render: req.render,
            ..ScrapeOptions::default()
        };
        let out = match self.scrape(url, &opts).await {
            Ok(o) => o,
            Err(e) => {
                page.error = Some(e.to_string());
                return page;
            }
        };
        page.url = out.final_url.clone();
        page.notices = out.notices;
        let base = &out.final_url;

        let mut fill = if prompt_only {
            Fill {
                missing: schema.fields().to_vec(),
                ..Fill::default()
            }
        } else {
            let html = out.raw_html.as_deref().unwrap_or_default();
            // shortcut: readers run inline; they are size-capped, move to a blocking task if slow.
            let mut f = map_structured(&read_all(html, base), schema, base);
            if let Err(e) = apply_selectors(html, base, &req.selectors, schema, &mut f, base) {
                page.error = Some(e.to_string());
                return page;
            }
            f
        };
        let missing = std::mem::take(&mut fill.missing);
        if !missing.is_empty() {
            match self.llm_client() {
                Ok(Some(client)) => {
                    let fr = FillRequest {
                        url: base,
                        page_text: &out.markdown,
                        missing: &missing,
                        schema,
                        instructions: req.instructions.as_deref(),
                        max_input_tokens: self.config.llm.max_input_tokens,
                    };
                    match client.fill(&fr).await {
                        Ok(f) => {
                            if !f.ungrounded.is_empty() {
                                page.notices.push(format!(
                                    "{} LLM value(s) not found in the page were dropped",
                                    f.ungrounded.len()
                                ));
                            }
                            for field in &missing {
                                let key = field.path.join(".");
                                let Some(v) = f.values.get(&key) else {
                                    continue;
                                };
                                if prompt_only && !prompt_result_ok(v) {
                                    page.notices
                                        .push("LLM answer over the size limits was dropped".into());
                                } else if set_missing(&mut fill.data, &field.path, v.clone()) {
                                    fill.provenance.extend(
                                        f.provenance.iter().filter(|p| p.field == key).cloned(),
                                    );
                                }
                            }
                        }
                        Err(_) => page.notices.push(FALLBACK_NOTICE.into()),
                    }
                }
                Ok(None) => {}
                Err(_) => page.notices.push(FALLBACK_NOTICE.into()),
            }
        }
        let still: Vec<&FieldSpec> = missing
            .iter()
            .filter(|f| !is_filled(&fill.data, &f.path))
            .collect();
        page.missing = still.iter().map(|f| f.path.join(".")).collect();
        let extra = prompt_only.then_some(req.instructions.as_deref()).flatten();
        page.candidates = candidates(&still, &out.markdown, base, extra);
        page.data = fill.data;
        page.provenance = fill.provenance;
        page
    }
}

/// Inserts `value` at the dotted `path`, creating parent objects, only when nothing is
/// there yet: layers (a) and (b) always win over the LLM.
fn set_missing(data: &mut Map<String, Value>, path: &[String], value: Value) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return false;
    };
    if rest.is_empty() {
        if data.contains_key(first) {
            return false;
        }
        data.insert(first.clone(), value);
        return true;
    }
    match data
        .entry(first.clone())
        .or_insert_with(|| Value::Object(Map::new()))
    {
        Value::Object(child) => set_missing(child, rest, value),
        _ => false,
    }
}

fn depth(v: &Value) -> usize {
    match v {
        Value::Object(m) => 1 + m.values().map(depth).max().unwrap_or(0),
        Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

fn prompt_result_ok(v: &Value) -> bool {
    v.as_object().is_some_and(|m| m.len() <= PROMPT_MAX_KEYS)
        && depth(v) <= PROMPT_MAX_DEPTH
        && serde_json::to_vec(v).is_ok_and(|b| b.len() <= PROMPT_MAX_BYTES)
}

/// Lowercase words of 3+ characters, splitting camelCase and punctuation.
fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in s.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && prev_lower) {
            if cur.chars().count() >= 3 {
                out.push(cur.to_lowercase());
            }
            cur.clear();
        }
        if c.is_alphanumeric() {
            cur.push(c);
        }
        prev_lower = c.is_lowercase();
    }
    if cur.chars().count() >= 3 {
        out.push(cur.to_lowercase());
    }
    out
}

/// Up to 3 passages per field (best term overlap first), dealt out round-robin so every
/// field gets its best passage before any gets a second, within the token budget.
fn candidates(
    fields: &[&FieldSpec],
    text: &str,
    url: &Url,
    extra_terms: Option<&str>,
) -> Vec<CandidatePassage> {
    if fields.is_empty() {
        return Vec::new();
    }
    let passages: Vec<(String, String)> = chunk(text)
        .into_iter()
        .map(|p| (p.to_lowercase(), p))
        .collect();
    let ranked: Vec<Vec<usize>> = fields
        .iter()
        .map(|f| {
            let mut terms = words(&f.path.join("."));
            terms.extend(f.description.iter().flat_map(|d| words(d)));
            terms.extend(extra_terms.iter().flat_map(|t| words(t)));
            terms.sort();
            terms.dedup();
            let mut scored: Vec<(usize, usize)> = passages
                .iter()
                .enumerate()
                .map(|(i, (lower, _))| {
                    (
                        terms.iter().filter(|t| lower.contains(t.as_str())).count(),
                        i,
                    )
                })
                .filter(|(s, _)| *s > 0)
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            scored
                .into_iter()
                .take(CANDIDATES_PER_FIELD)
                .map(|(_, i)| i)
                .collect()
        })
        .collect();
    let (mut out, mut used) = (Vec::new(), 0);
    for rank in 0..CANDIDATES_PER_FIELD {
        for (field, idxs) in fields.iter().zip(&ranked) {
            let Some(&i) = idxs.get(rank) else { continue };
            let text = &passages[i].1;
            let tokens = est_tokens(text);
            if used + tokens > CANDIDATE_TOKEN_BUDGET {
                continue;
            }
            used += tokens;
            out.push(CandidatePassage {
                field: field.path.join("."),
                url: url.clone(),
                text: text.clone(),
                est_tokens: tokens,
            });
        }
    }
    out
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

fn merge_into(dst: &mut Map<String, Value>, src: &Map<String, Value>) {
    for (k, v) in src {
        match dst.get_mut(k) {
            Some(cur) => merge_value(cur, v),
            None if !is_empty(v) => {
                dst.insert(k.clone(), dedupe(v));
            }
            None => {}
        }
    }
}

fn dedupe(v: &Value) -> Value {
    match v {
        Value::Array(a) => {
            let mut out: Vec<Value> = Vec::new();
            for x in a {
                if !out.contains(x) {
                    out.push(x.clone());
                }
            }
            Value::Array(out)
        }
        other => other.clone(),
    }
}

fn merge_value(cur: &mut Value, new: &Value) {
    if let (Value::Object(a), Value::Object(b)) = (&mut *cur, new) {
        merge_into(a, b);
    } else if let (Value::Array(a), Value::Array(b)) = (&*cur, new) {
        let mut all = a.clone();
        all.extend(b.iter().cloned());
        *cur = dedupe(&Value::Array(all));
    } else if is_empty(cur) && !is_empty(new) {
        *cur = dedupe(new);
    }
}

/// Per field the first non-empty value in page order; arrays are concatenated and
/// deduped. `valid` and `errors` come from the whole schema (`None`: prompt-only, valid).
pub fn merge_pages(
    schema: Option<&ExtractSchema>,
    pages: &[PageExtraction],
) -> (Value, bool, Vec<String>) {
    let mut data = Map::new();
    for p in pages {
        merge_into(&mut data, &p.data);
    }
    let data = Value::Object(data);
    let errors = schema.map(|s| s.validate(&data)).unwrap_or_default();
    (data, errors.is_empty(), errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_answer_caps() {
        assert!(
            prompt_result_ok(&json!({"a": {"b": {"c": {"d": 1}}}})),
            "depth 4"
        );
        assert!(!prompt_result_ok(&json!("text")), "must be an object");
        assert!(
            !prompt_result_ok(&json!({"a": {"b": {"c": {"d": {"e": 1}}}}})),
            "depth 5"
        );
        let wide: Map<String, Value> = (0..51).map(|i| (format!("k{i}"), json!(1))).collect();
        assert!(!prompt_result_ok(&Value::Object(wide)));
        assert!(!prompt_result_ok(
            &json!({"a": "x".repeat(PROMPT_MAX_BYTES)})
        ));
    }

    #[test]
    fn set_missing_never_overwrites() {
        let mut d = json!({"name": "A", "offers": {"price": 1}})
            .as_object()
            .unwrap()
            .clone();
        assert!(!set_missing(&mut d, &["name".into()], json!("B")));
        assert!(!set_missing(
            &mut d,
            &["offers".into(), "price".into()],
            json!(2)
        ));
        assert!(set_missing(
            &mut d,
            &["offers".into(), "currency".into()],
            json!("USD")
        ));
        assert!(set_missing(&mut d, &["x".into(), "y".into()], json!(3)));
        assert_eq!(
            Value::Object(d),
            json!({"name": "A", "offers": {"price": 1, "currency": "USD"}, "x": {"y": 3}})
        );
    }

    #[test]
    fn camel_case_words() {
        assert_eq!(words("offers.lowPrice, in"), ["offers", "low", "price"]);
    }
}
