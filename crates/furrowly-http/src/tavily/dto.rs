//! Tavily wire types.
//!
//! Request structs keep every field Furrowly does not understand in `extra` and
//! methods that cannot be honored in dedicated `Value` fields, so the routes can
//! name them in the `X-Furrowly-Ignored` header instead of rejecting the body.
//!
//! `X-Furrowly-Notices` (on `/search` and `/extract`, when there is anything to say) lists, in
//! at most 512 printable ASCII characters joined by `; `, why a result list may be short or
//! empty: a provider that failed or ignored a filter, a page that rendered badly. The Tavily
//! response has no field for this, so SDK users read the header.

use chrono::{Days, NaiveDate};
use furrowly_core::answer::AnswerDepth;
use furrowly_core::filters::{Category, FilterError, SearchFilters};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

fn default_max_results() -> u32 {
    10
}

fn default_chunks_per_source() -> u32 {
    3
}

/// A field Tavily accepts as either a single value or an array of them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> Default for OneOrMany<T> {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl<T> OneOrMany<T> {
    pub fn into_vec(self) -> Vec<T> {
        match self {
            Self::One(value) => vec![value],
            Self::Many(values) => values,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct TavilySearchDto {
    pub query: String,
    pub search_depth: Option<String>,
    pub topic: Option<String>,
    pub time_range: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    #[serde(default = "default_max_results")]
    pub max_results: u32,
    #[serde(default = "default_chunks_per_source")]
    pub chunks_per_source: u32,
    #[serde(default)]
    pub include_domains: Vec<String>,
    #[serde(default)]
    pub exclude_domains: Vec<String>,
    pub country: Option<String>,
    pub language: Option<String>,
    #[serde(default)]
    pub include_answer: Value,
    #[serde(default)]
    pub include_raw_content: Value,
    #[serde(default)]
    pub include_images: Value,
    #[serde(default)]
    pub include_image_descriptions: Value,
    #[serde(default)]
    pub include_favicon: bool,
    #[serde(default)]
    pub include_published_date: bool,
    #[serde(default)]
    pub exact_match: bool,
    #[serde(default)]
    pub include_usage: bool,
    #[serde(default)]
    pub auto_parameters: Value,
    #[serde(default)]
    pub safe_search: Value,
    #[serde(default)]
    pub max_age_hours: Value,
    #[serde(default)]
    pub include_domains_mode: Value,
    #[serde(default)]
    pub filter_by_published_date: Value,
    #[serde(default)]
    pub filter_by_language: Value,
    /// Seconds: the whole request's deadline. A number is clamped to 1-60; anything else
    /// is ignored (as before D2, when `/search` ignored the field), never refused.
    #[serde(default)]
    pub timeout: Value,
    pub api_key: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct TavilyExtractDto {
    pub urls: OneOrMany<String>,
    pub query: Option<String>,
    pub chunks_per_source: u32,
    pub extract_depth: String,
    pub format: String,
    pub timeout: Option<f64>,
    pub include_images: Value,
    pub include_favicon: bool,
    pub include_usage: bool,
    pub include_published_date: Value,
    pub api_key: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for TavilyExtractDto {
    fn default() -> Self {
        Self {
            urls: OneOrMany::Many(Vec::new()),
            query: None,
            chunks_per_source: 3,
            extract_depth: "basic".to_owned(),
            format: "markdown".to_owned(),
            timeout: None,
            include_images: Value::Null,
            include_favicon: false,
            include_usage: false,
            include_published_date: Value::Null,
            api_key: None,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TavilySearchResponse {
    pub query: String,
    pub images: Vec<Value>,
    pub results: Vec<TavilyResult>,
    pub response_time: f64,
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    /// LLM-written, derived from untrusted pages; `[n]` cites the n-th entry of `results`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TavilyResult {
    pub title: String,
    pub url: String,
    pub content: String,
    pub score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favicon: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TavilyExtractResponse {
    pub results: Vec<TavilyExtracted>,
    pub failed_results: Vec<TavilyFailed>,
    pub response_time: f64,
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TavilyExtracted {
    pub url: String,
    pub raw_content: String,
    #[serde(default)]
    pub images: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favicon: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TavilyFailed {
    pub url: String,
    pub error: String,
    /// Furrowly extension: the scrape status (`access_denied`, `rate_limited`, ...) and whether
    /// trying again can work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TavilyErrorDto {
    pub detail: TavilyErrorDetail,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TavilyErrorDetail {
    pub error: String,
}

/// Day count for Tavily's `time_range` names and single-letter aliases.
pub fn tavily_time_range_days(s: &str) -> Option<u32> {
    match s.trim().to_ascii_lowercase().as_str() {
        "day" | "d" => Some(1),
        "week" | "w" => Some(7),
        "month" | "m" => Some(31),
        "year" | "y" => Some(365),
        _ => None,
    }
}

fn is_unset(value: &Value) -> bool {
    value.is_null() || value == &Value::Bool(false)
}

fn dedup(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names.dedup();
    names
}

/// The answer depth `include_answer` asks for: `true` or "basic", or "advanced".
pub fn answer_depth(value: &Value) -> Option<AnswerDepth> {
    match value {
        Value::Bool(true) => Some(AnswerDepth::Basic),
        Value::String(s) if s.eq_ignore_ascii_case("basic") => Some(AnswerDepth::Basic),
        Value::String(s) if s.eq_ignore_ascii_case("advanced") => Some(AnswerDepth::Advanced),
        _ => None,
    }
}

/// Search fields accepted but ignored, plus unknown fields; defaults are omitted.
pub fn search_ignored(d: &TavilySearchDto) -> Vec<String> {
    let mut ignored: Vec<String> = d.extra.keys().cloned().collect();
    if let Some(depth) = d.search_depth.as_deref()
        && !depth.is_empty()
        && !depth.eq_ignore_ascii_case("basic")
    {
        ignored.push("search_depth".to_owned());
    }
    if let Some(topic) = d.topic.as_deref()
        && !topic.eq_ignore_ascii_case("general")
        && !topic.eq_ignore_ascii_case("news")
    {
        ignored.push("topic".to_owned());
    }
    for (name, value) in [
        ("auto_parameters", &d.auto_parameters),
        ("filter_by_language", &d.filter_by_language),
        ("filter_by_published_date", &d.filter_by_published_date),
        ("include_domains_mode", &d.include_domains_mode),
        ("include_image_descriptions", &d.include_image_descriptions),
        ("include_images", &d.include_images),
        ("max_age_hours", &d.max_age_hours),
        ("safe_search", &d.safe_search),
    ] {
        if !is_unset(value) {
            ignored.push(name.to_owned());
        }
    }
    if !d.timeout.is_null() && !d.timeout.is_number() {
        ignored.push("timeout".to_owned());
    }
    // An answer that was asked for but not produced is reported by the handler.
    if !is_unset(&d.include_answer) && answer_depth(&d.include_answer).is_none() {
        ignored.push("include_answer".to_owned());
    }
    dedup(ignored)
}

/// Extract fields accepted but ignored, plus unknown fields; defaults are omitted.
pub fn extract_ignored(d: &TavilyExtractDto) -> Vec<String> {
    let mut ignored: Vec<String> = d.extra.keys().cloned().collect();
    for (name, value) in [
        ("include_images", &d.include_images),
        ("include_published_date", &d.include_published_date),
    ] {
        if !is_unset(value) {
            ignored.push(name.to_owned());
        }
    }
    dedup(ignored)
}

fn parse_date(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").ok()
}

/// Translates a Tavily search body into the engine's filters. `time_range`
/// becomes a start date relative to `today` when the body has no `start_date`.
pub fn to_filters(d: &TavilySearchDto, today: NaiveDate) -> Result<SearchFilters, FilterError> {
    let mut filters = SearchFilters {
        include_domains: d.include_domains.clone(),
        exclude_domains: d.exclude_domains.clone(),
        date_from: d.start_date.as_deref().and_then(parse_date),
        date_to: d.end_date.as_deref().and_then(parse_date),
        language: d.language.clone(),
        country: d.country.clone(),
        category: d
            .topic
            .as_deref()
            .filter(|topic| topic.eq_ignore_ascii_case("news"))
            .map(|_| Category::News),
        ..SearchFilters::default()
    };
    if filters.date_from.is_none() {
        filters.date_from = d
            .time_range
            .as_deref()
            .and_then(tavily_time_range_days)
            .and_then(|days| today.checked_sub_days(Days::new(u64::from(days))));
    }
    filters.normalized()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use serde_json::json;

    fn search(value: serde_json::Value) -> TavilySearchDto {
        serde_json::from_value(value).expect("search dto")
    }

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 29).expect("date")
    }

    #[test]
    fn urls_accepts_string_or_array() {
        let one: TavilyExtractDto =
            serde_json::from_value(json!({"urls": "https://example.com"})).expect("string urls");
        assert_eq!(one.urls.into_vec(), vec!["https://example.com".to_string()]);

        let many: TavilyExtractDto =
            serde_json::from_value(json!({"urls": ["https://a.example", "https://b.example"]}))
                .expect("array urls");
        assert_eq!(many.urls.into_vec().len(), 2);
    }

    #[test]
    fn include_answer_values_map_to_depths() {
        for (value, depth) in [
            (json!(true), Some(AnswerDepth::Basic)),
            (json!("basic"), Some(AnswerDepth::Basic)),
            (json!("advanced"), Some(AnswerDepth::Advanced)),
            (json!(false), None),
            (Value::Null, None),
            (json!("deep"), None),
        ] {
            assert_eq!(answer_depth(&value), depth, "{value}");
        }
        // A supported value is not "ignored" here; the handler adds it when no answer came back.
        let dto = search(json!({"query": "rust", "include_answer": true}));
        assert!(!search_ignored(&dto).contains(&"include_answer".to_string()));
        let unknown = search(json!({"query": "rust", "include_answer": "deep"}));
        assert!(search_ignored(&unknown).contains(&"include_answer".to_string()));
    }

    #[test]
    fn time_range_aliases() {
        assert_eq!(tavily_time_range_days("w"), Some(7));
        assert_eq!(tavily_time_range_days("day"), Some(1));
        assert_eq!(tavily_time_range_days("m"), Some(31));
        assert_eq!(tavily_time_range_days("year"), Some(365));
        assert_eq!(tavily_time_range_days("decade"), None);
    }

    #[test]
    fn to_filters_maps_country_name() {
        let filters = to_filters(
            &search(json!({"query": "rust", "country": "united kingdom"})),
            today(),
        )
        .expect("filters");
        assert_eq!(filters.country.as_deref(), Some("GB"));
    }

    #[test]
    fn response_has_request_id_and_images_array() {
        let response = TavilySearchResponse {
            query: "rust".into(),
            images: Vec::new(),
            results: vec![TavilyResult {
                title: "A".into(),
                url: "https://example.com/a".into(),
                content: "hi".into(),
                score: 1.0,
                raw_content: None,
                published_date: None,
                favicon: None,
            }],
            response_time: 0.5,
            request_id: "request-1".into(),
            usage: None,
            answer: None,
        };
        let value = serde_json::to_value(&response).expect("json");
        assert_eq!(value["request_id"], "request-1");
        assert_eq!(value["images"], json!([]));
        assert!(value["results"][0].get("raw_content").is_none());
    }

    #[test]
    fn defaults_apply() {
        let dto = search(json!({"query": "rust"}));
        assert_eq!(dto.max_results, 10);
        assert_eq!(dto.chunks_per_source, 3);

        let extract: TavilyExtractDto =
            serde_json::from_value(json!({"urls": []})).expect("extract");
        assert_eq!(extract.chunks_per_source, 3);
        assert_eq!(extract.extract_depth, "basic");
        assert_eq!(extract.format, "markdown");
    }

    #[test]
    fn search_ignored_lists_only_nondefault_fields() {
        let dto = search(json!({
            "query": "rust",
            "search_depth": "advanced",
            "topic": "finance",
            "include_answer": "deep",
            "include_images": true,
            "safe_search": true,
            "max_age_hours": 24,
            "include_domains_mode": "enforce",
            "filter_by_published_date": true,
            "filter_by_language": true,
            "future_field": 1
        }));
        let ignored = search_ignored(&dto);
        for name in [
            "search_depth",
            "topic",
            "include_answer",
            "include_images",
            "safe_search",
            "max_age_hours",
            "include_domains_mode",
            "filter_by_published_date",
            "filter_by_language",
            "future_field",
        ] {
            assert!(ignored.contains(&name.to_string()), "{name} missing");
        }

        let supported = search(json!({
            "query": "rust",
            "time_range": "week",
            "start_date": "2026-11-01",
            "end_date": "2026-11-20",
            "include_domains": ["example.com"],
            "exclude_domains": ["spam.example"],
            "country": "united states",
            "language": "english",
            "include_raw_content": true,
            "include_favicon": true,
            "include_published_date": true,
            "exact_match": true,
            "include_usage": true,
            "api_key": "tvly-key"
        }));
        assert!(search_ignored(&supported).is_empty());
    }

    #[test]
    fn extract_ignored_lists_only_nondefault_fields() {
        let extract: TavilyExtractDto = serde_json::from_value(json!({
            "urls": ["https://example.com"],
            "include_images": true,
            "include_published_date": true,
            "future_field": 1
        }))
        .expect("extract");
        assert_eq!(
            extract_ignored(&extract),
            vec![
                "future_field".to_string(),
                "include_images".to_string(),
                "include_published_date".to_string()
            ]
        );

        let supported: TavilyExtractDto = serde_json::from_value(json!({
            "urls": "https://example.com",
            "query": "price",
            "chunks_per_source": 3,
            "extract_depth": "advanced",
            "format": "text",
            "timeout": 30.0,
            "include_favicon": true,
            "include_usage": true,
            "api_key": "tvly-key"
        }))
        .expect("extract");
        assert!(extract_ignored(&supported).is_empty());
    }

    #[test]
    fn to_filters_maps_topic_domains_dates_and_language() {
        let filters = to_filters(
            &search(json!({
                "query": "rust",
                "topic": "news",
                "time_range": "w",
                "include_domains": ["https://WWW.Example.com/x"],
                "exclude_domains": ["spam.example"],
                "language": "english"
            })),
            today(),
        )
        .expect("filters");
        assert_eq!(filters.category, Some(Category::News));
        assert_eq!(filters.include_domains, vec!["example.com".to_string()]);
        assert_eq!(filters.exclude_domains, vec!["spam.example".to_string()]);
        assert_eq!(filters.language.as_deref(), Some("en"));
        assert_eq!(filters.date_from, NaiveDate::from_ymd_opt(2026, 11, 22));

        let filters = to_filters(
            &search(json!({
                "query": "rust",
                "topic": "finance",
                "start_date": "2026-11-01",
                "end_date": "2026-11-20"
            })),
            today(),
        )
        .expect("filters");
        assert_eq!(filters.category, None);
        assert_eq!(filters.date_from, NaiveDate::from_ymd_opt(2026, 11, 1));
        assert_eq!(filters.date_to, NaiveDate::from_ymd_opt(2026, 11, 20));
    }

    #[test]
    fn to_filters_rejects_bad_filters() {
        assert_eq!(
            to_filters(
                &search(json!({"query": "rust", "language": "klingon"})),
                today()
            )
            .unwrap_err(),
            FilterError::BadLanguage("klingon".into())
        );
        assert_eq!(
            to_filters(
                &search(json!({"query": "rust", "country": "atlantis"})),
                today()
            )
            .unwrap_err(),
            FilterError::BadCountry("atlantis".into())
        );
    }

    #[test]
    fn hostile_bodies_error_without_panicking() {
        assert!(
            serde_json::from_value::<TavilySearchDto>(json!({"query": 7})).is_err(),
            "non-string query"
        );
        assert!(
            serde_json::from_value::<TavilySearchDto>(json!({"query": "x", "max_results": -1}))
                .is_err(),
            "negative max_results"
        );
        assert!(
            serde_json::from_value::<TavilyExtractDto>(json!({"urls": [7]})).is_err(),
            "non-string url"
        );

        let deep = format!("{}1{}", "{\"a\":".repeat(200), "}".repeat(200));
        let body = format!(r#"{{"query":"rust","future":{deep}}}"#);
        assert!(serde_json::from_str::<TavilySearchDto>(&body).is_err());
    }
}
