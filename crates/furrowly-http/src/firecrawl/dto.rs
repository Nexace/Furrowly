//! Firecrawl v1/v2 wire types.
//!
//! Request structs keep every field Furrowly does not understand in `extra` so the
//! routes can name them in `data.warning`; fields whose meaning cannot be honored
//! (unsupported formats/actions, TLS and robots bypasses) are reported as rejected.

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

/// A requested output format: a bare string (`"markdown"`, v1 `"screenshot@fullPage"`)
/// or an object with a `type` tag.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum FormatSpec {
    #[default]
    Markdown,
    Html,
    RawHtml,
    Links,
    Screenshot {
        full_page: bool,
    },
    Json {
        schema: Option<Value>,
        prompt: Option<String>,
    },
    Other(String),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FormatRepr {
    Name(String),
    Object(FormatObject),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FormatObject {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    full_page: bool,
    schema: Option<Value>,
    prompt: Option<String>,
}

impl<'de> Deserialize<'de> for FormatSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match FormatRepr::deserialize(deserializer)? {
            FormatRepr::Name(name) => match name.as_str() {
                "markdown" => Self::Markdown,
                "html" => Self::Html,
                "rawHtml" => Self::RawHtml,
                "links" => Self::Links,
                "screenshot" => Self::Screenshot { full_page: false },
                "screenshot@fullPage" => Self::Screenshot { full_page: true },
                "json" => Self::Json {
                    schema: None,
                    prompt: None,
                },
                other => Self::Other(other.to_string()),
            },
            FormatRepr::Object(object) => match object.kind.as_str() {
                "markdown" => Self::Markdown,
                "html" => Self::Html,
                "rawHtml" => Self::RawHtml,
                "links" => Self::Links,
                "screenshot" => Self::Screenshot {
                    full_page: object.full_page,
                },
                "json" => Self::Json {
                    schema: object.schema,
                    prompt: object.prompt,
                },
                other => Self::Other(other.to_string()),
            },
        })
    }
}

/// A browser action: an object with a `type` tag (v1 and v2) or a bare string.
#[derive(Debug, Clone, PartialEq)]
pub enum ActionSpec {
    Wait {
        milliseconds: Option<u64>,
        selector: Option<String>,
    },
    Click {
        selector: String,
    },
    Write {
        text: String,
    },
    Press {
        key: String,
    },
    Scroll {
        direction: Option<String>,
        selector: Option<String>,
    },
    Screenshot {
        full_page: bool,
    },
    Scrape,
    Other(String),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ActionRepr {
    Name(String),
    Object(ActionObject),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActionObject {
    #[serde(rename = "type")]
    kind: String,
    milliseconds: Option<u64>,
    selector: Option<String>,
    text: Option<String>,
    key: Option<String>,
    direction: Option<String>,
    #[serde(default)]
    full_page: bool,
}

impl ActionSpec {
    fn from_object(object: ActionObject) -> Result<Self, String> {
        Ok(match object.kind.as_str() {
            "wait" => Self::Wait {
                milliseconds: object.milliseconds,
                selector: object.selector,
            },
            "click" => Self::Click {
                selector: object.selector.ok_or("click action needs a selector")?,
            },
            "write" => Self::Write {
                text: object.text.ok_or("write action needs text")?,
            },
            "press" => Self::Press {
                key: object.key.ok_or("press action needs a key")?,
            },
            "scroll" => Self::Scroll {
                direction: object.direction,
                selector: object.selector,
            },
            "screenshot" => Self::Screenshot {
                full_page: object.full_page,
            },
            "scrape" => Self::Scrape,
            other => Self::Other(other.to_string()),
        })
    }
}

impl<'de> Deserialize<'de> for ActionSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match ActionRepr::deserialize(deserializer)? {
            ActionRepr::Name(name) => Ok(match name.as_str() {
                "wait" => Self::Wait {
                    milliseconds: None,
                    selector: None,
                },
                "screenshot" => Self::Screenshot { full_page: false },
                "scrape" => Self::Scrape,
                other => Self::Other(other.to_string()),
            }),
            ActionRepr::Object(object) => Self::from_object(object).map_err(D::Error::custom),
        }
    }
}

/// `profile: {name}`; `saveChanges` and other profile keys are ignored.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ProfileDto {
    pub name: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Scrape options shared by `/v2/scrape`, crawl, batch and extract.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ScrapeOptionsDto {
    pub formats: Vec<FormatSpec>,
    pub only_main_content: bool,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub wait_for: u64,
    pub timeout: u64,
    pub max_age: u64,
    pub store_in_cache: bool,
    pub remove_base64_images: bool,
    pub actions: Vec<ActionSpec>,
    pub profile: Option<ProfileDto>,
    pub skip_tls_verification: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for ScrapeOptionsDto {
    fn default() -> Self {
        Self {
            formats: vec![FormatSpec::Markdown],
            only_main_content: true,
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            wait_for: 0,
            timeout: 60_000,
            max_age: 172_800_000,
            store_in_cache: true,
            remove_base64_images: true,
            actions: Vec::new(),
            profile: None,
            skip_tls_verification: None,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ScrapeRequestDto {
    pub url: String,
    #[serde(flatten)]
    pub opts: ScrapeOptionsDto,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct CrawlRequestDto {
    pub url: String,
    pub include_paths: Vec<String>,
    pub exclude_paths: Vec<String>,
    pub regex_on_full_url: bool,
    pub max_discovery_depth: Option<u32>,
    pub sitemap: Option<String>,
    pub ignore_query_parameters: bool,
    pub limit: Option<u32>,
    pub crawl_entire_domain: bool,
    pub allow_subdomains: bool,
    pub delay: Option<f64>,
    pub max_concurrency: Option<u32>,
    pub webhook: Option<WebhookDto>,
    pub scrape_options: Option<ScrapeOptionsDto>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct MapRequestDto {
    pub url: String,
    pub search: Option<String>,
    pub sitemap: Option<String>,
    pub include_subdomains: bool,
    pub ignore_query_parameters: bool,
    pub limit: Option<u32>,
    pub timeout: Option<u64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct BatchScrapeRequestDto {
    pub urls: Vec<String>,
    pub webhook: Option<WebhookDto>,
    pub max_concurrency: Option<u32>,
    #[serde(rename = "ignoreInvalidURLs", alias = "ignoreInvalidUrls")]
    pub ignore_invalid_urls: bool,
    pub scrape_options: Option<ScrapeOptionsDto>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ExtractRequestDto {
    pub urls: Vec<String>,
    pub schema: Option<Value>,
    pub prompt: Option<String>,
    pub show_sources: bool,
    pub include_subdomains: bool,
    pub ignore_sitemap: bool,
    #[serde(rename = "ignoreInvalidURLs", alias = "ignoreInvalidUrls")]
    pub ignore_invalid_urls: bool,
    pub scrape_options: Option<ScrapeOptionsDto>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Firecrawl's webhook: an object, or the bare URL string v1 accepted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WebhookDto {
    pub url: String,
    pub headers: Option<BTreeMap<String, String>>,
    pub metadata: Option<Value>,
    pub events: Option<Vec<String>>,
    pub extra: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WebhookRepr {
    Url(String),
    Object(WebhookObject),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebhookObject {
    url: String,
    headers: Option<BTreeMap<String, String>>,
    metadata: Option<Value>,
    events: Option<Vec<String>>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl<'de> Deserialize<'de> for WebhookDto {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match WebhookRepr::deserialize(deserializer)? {
            WebhookRepr::Url(url) => Self {
                url,
                ..Self::default()
            },
            WebhookRepr::Object(object) => Self {
                url: object.url,
                headers: object.headers,
                metadata: object.metadata,
                events: object.events,
                extra: object.extra,
            },
        })
    }
}

fn dedup(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names.dedup();
    names
}

/// Scrape-option fields accepted but ignored, and fields whose meaning is rejected.
pub fn ignored_and_rejected(opts: &ScrapeOptionsDto) -> (Vec<String>, Vec<String>) {
    let mut ignored: Vec<String> = opts.extra.keys().cloned().collect();
    if let Some(profile) = &opts.profile {
        ignored.extend(profile.extra.keys().map(|key| format!("profile.{key}")));
    }
    if opts.skip_tls_verification == Some(false) {
        ignored.push("skipTlsVerification".to_string());
    }

    let mut rejected: Vec<String> = opts
        .formats
        .iter()
        .filter_map(|format| match format {
            FormatSpec::Other(name) => Some(name.clone()),
            _ => None,
        })
        .collect();
    rejected.extend(opts.actions.iter().filter_map(|action| match action {
        ActionSpec::Other(name) => Some(name.clone()),
        _ => None,
    }));
    if opts.skip_tls_verification == Some(true) {
        rejected.push("skipTlsVerification".to_string());
    }

    (dedup(ignored), dedup(rejected))
}

pub fn crawl_ignored_and_rejected(crawl: &CrawlRequestDto) -> (Vec<String>, Vec<String>) {
    let (mut ignored, mut rejected) = crawl
        .scrape_options
        .as_ref()
        .map(ignored_and_rejected)
        .unwrap_or_default();
    for (key, value) in &crawl.extra {
        if key == "ignoreRobotsTxt" && value.as_bool() == Some(true) {
            rejected.push(key.clone());
        } else {
            ignored.push(key.clone());
        }
    }
    (dedup(ignored), dedup(rejected))
}

pub fn map_ignored_and_rejected(map: &MapRequestDto) -> (Vec<String>, Vec<String>) {
    (dedup(map.extra.keys().cloned().collect()), Vec::new())
}

pub fn batch_ignored_and_rejected(batch: &BatchScrapeRequestDto) -> (Vec<String>, Vec<String>) {
    let (mut ignored, rejected) = batch
        .scrape_options
        .as_ref()
        .map(ignored_and_rejected)
        .unwrap_or_default();
    ignored.extend(batch.extra.keys().cloned());
    (dedup(ignored), rejected)
}

pub fn extract_ignored_and_rejected(extract: &ExtractRequestDto) -> (Vec<String>, Vec<String>) {
    let (mut ignored, rejected) = extract
        .scrape_options
        .as_ref()
        .map(ignored_and_rejected)
        .unwrap_or_default();
    ignored.extend(extract.extra.keys().cloned());
    (dedup(ignored), rejected)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScrapeResponseDto {
    pub success: bool,
    pub data: DocumentDto,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DocumentDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub metadata: MetadataDto,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(rename = "sourceURL", skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Furrowly extension: how the scrape ended (`success`, `unchanged`, a stale copy's failure).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrape_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JobStartedDto {
    pub success: bool,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(rename = "invalidURLs", skip_serializing_if = "Option::is_none")]
    pub invalid_urls: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JobStatusDto {
    /// The official SDKs treat a status body without `success: true` as an error.
    pub success: bool,
    pub status: String,
    pub total: u64,
    pub completed: u64,
    pub credits_used: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Vec<DocumentDto>>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExtractStatusDto {
    pub success: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MapResponseDto {
    pub success: bool,
    pub links: Vec<MapLinkDto>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MapLinkDto {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ErrorDto {
    pub success: bool,
    pub error: String,
}

impl ErrorDto {
    pub fn new(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: error.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn options(v: serde_json::Value) -> ScrapeOptionsDto {
        serde_json::from_value(v).expect("scrape options deserialize")
    }

    #[test]
    fn formats_accept_strings_and_objects() {
        let opts = options(json!({
            "formats": [
                "markdown",
                {"type": "json", "schema": {"type": "object"}, "prompt": "Extract the price"},
                {"type": "screenshot", "fullPage": true},
                "html",
                "rawHtml",
                "links",
                "screenshot"
            ]
        }));
        assert_eq!(
            opts.formats,
            vec![
                FormatSpec::Markdown,
                FormatSpec::Json {
                    schema: Some(json!({"type": "object"})),
                    prompt: Some("Extract the price".into()),
                },
                FormatSpec::Screenshot { full_page: true },
                FormatSpec::Html,
                FormatSpec::RawHtml,
                FormatSpec::Links,
                FormatSpec::Screenshot { full_page: false },
            ]
        );
    }

    #[test]
    fn v1_screenshot_fullpage_string() {
        let opts = options(json!({"formats": ["screenshot@fullPage"]}));
        assert_eq!(
            opts.formats,
            vec![FormatSpec::Screenshot { full_page: true }]
        );
    }

    #[test]
    fn scrape_options_default_to_firecrawl_values() {
        let req: ScrapeRequestDto =
            serde_json::from_value(json!({"url": "https://example.com"})).expect("scrape request");
        assert_eq!(req.url, "https://example.com");
        assert_eq!(req.opts.formats, vec![FormatSpec::Markdown]);
        assert!(req.opts.only_main_content);
        assert!(req.opts.include_tags.is_empty());
        assert!(req.opts.exclude_tags.is_empty());
        assert_eq!(req.opts.wait_for, 0);
        assert_eq!(req.opts.timeout, 60_000);
        assert_eq!(req.opts.max_age, 172_800_000);
        assert!(req.opts.store_in_cache);
        assert!(req.opts.remove_base64_images);
        assert!(req.opts.actions.is_empty());
    }

    #[test]
    fn unknown_fields_are_collected() {
        let req: ScrapeRequestDto = serde_json::from_value(
            json!({"url": "https://example.com", "proxy": "stealth", "futureFlag": 1}),
        )
        .expect("scrape request");
        let (ignored, rejected) = ignored_and_rejected(&req.opts);
        assert!(
            ignored.contains(&"proxy".to_string()),
            "ignored: {ignored:?}"
        );
        assert!(
            ignored.contains(&"futureFlag".to_string()),
            "ignored: {ignored:?}"
        );
        assert!(rejected.is_empty(), "rejected: {rejected:?}");
    }

    #[test]
    fn profile_extra_fields_are_ignored() {
        let opts = options(json!({"profile": {"name": "work", "saveChanges": true}}));
        let (ignored, _) = ignored_and_rejected(&opts);
        assert!(
            ignored.contains(&"profile.saveChanges".to_string()),
            "ignored: {ignored:?}"
        );
    }

    #[test]
    fn meaning_changing_fields_are_rejected() {
        let req: ScrapeRequestDto = serde_json::from_value(json!({
            "url": "https://example.com",
            "skipTlsVerification": true,
            "formats": ["summary"],
            "actions": [{"type": "executeJavascript", "script": "alert(1)"}]
        }))
        .expect("scrape request");
        let (_, rejected) = ignored_and_rejected(&req.opts);
        for expected in ["skipTlsVerification", "summary", "executeJavascript"] {
            assert!(
                rejected.contains(&expected.to_string()),
                "rejected: {rejected:?}"
            );
        }
    }

    #[test]
    fn skip_tls_verification_false_is_only_ignored() {
        let opts = options(json!({"skipTlsVerification": false}));
        let (ignored, rejected) = ignored_and_rejected(&opts);
        assert!(ignored.contains(&"skipTlsVerification".to_string()));
        assert!(rejected.is_empty(), "rejected: {rejected:?}");
    }

    #[test]
    fn actions_deserialize_from_objects() {
        let req: ScrapeRequestDto = serde_json::from_value(json!({
            "url": "https://example.com",
            "actions": [
                {"type": "wait", "milliseconds": 500, "selector": "#ready"},
                {"type": "click", "selector": "button.more"},
                {"type": "write", "text": "hello"},
                {"type": "press", "key": "Enter"},
                {"type": "scroll", "direction": "down"},
                {"type": "screenshot", "fullPage": true},
                {"type": "scrape"}
            ]
        }))
        .expect("scrape request");
        assert_eq!(
            req.opts.actions,
            vec![
                ActionSpec::Wait {
                    milliseconds: Some(500),
                    selector: Some("#ready".into()),
                },
                ActionSpec::Click {
                    selector: "button.more".into(),
                },
                ActionSpec::Write {
                    text: "hello".into(),
                },
                ActionSpec::Press {
                    key: "Enter".into(),
                },
                ActionSpec::Scroll {
                    direction: Some("down".into()),
                    selector: None,
                },
                ActionSpec::Screenshot { full_page: true },
                ActionSpec::Scrape,
            ]
        );
    }

    #[test]
    fn crawl_ignore_robots_true_is_rejected() {
        let crawl: CrawlRequestDto = serde_json::from_value(json!({
            "url": "https://example.com",
            "ignoreRobotsTxt": true,
            "allowExternalLinks": true,
            "scrapeOptions": {"proxy": "stealth"}
        }))
        .expect("crawl request");
        let (ignored, rejected) = crawl_ignored_and_rejected(&crawl);
        assert!(
            rejected.contains(&"ignoreRobotsTxt".to_string()),
            "rejected: {rejected:?}"
        );
        assert!(
            ignored.contains(&"allowExternalLinks".to_string()),
            "ignored: {ignored:?}"
        );
        assert!(
            ignored.contains(&"proxy".to_string()),
            "ignored: {ignored:?}"
        );
    }

    #[test]
    fn map_batch_and_extract_collect_their_ignored_fields() {
        let map: MapRequestDto = serde_json::from_value(json!({
            "url": "https://example.com",
            "ignoreCache": true,
            "location": {"country": "US"}
        }))
        .expect("map request");
        let (ignored, rejected) = map_ignored_and_rejected(&map);
        assert!(ignored.contains(&"ignoreCache".to_string()));
        assert!(ignored.contains(&"location".to_string()));
        assert!(rejected.is_empty(), "rejected: {rejected:?}");

        let batch: BatchScrapeRequestDto = serde_json::from_value(json!({
            "urls": ["https://example.com"],
            "zeroDataRetention": true
        }))
        .expect("batch request");
        let (ignored, _) = batch_ignored_and_rejected(&batch);
        assert!(ignored.contains(&"zeroDataRetention".to_string()));

        let extract: ExtractRequestDto = serde_json::from_value(json!({
            "urls": ["https://example.com/*"],
            "schema": {"type": "object"},
            "prompt": "price",
            "enableWebSearch": true,
            "scrapeOptions": {"formats": ["summary"]}
        }))
        .expect("extract request");
        let (ignored, rejected) = extract_ignored_and_rejected(&extract);
        assert!(ignored.contains(&"enableWebSearch".to_string()));
        assert!(
            rejected.contains(&"summary".to_string()),
            "rejected: {rejected:?}"
        );
        assert_eq!(extract.prompt.as_deref(), Some("price"));
    }

    #[test]
    fn responses_match_firecrawl_casing() {
        let doc = DocumentDto {
            markdown: Some("# hi".into()),
            raw_html: Some("<h1>hi</h1>".into()),
            metadata: MetadataDto {
                source_url: Some("https://example.com".into()),
                status_code: Some(200),
                ..Default::default()
            },
            ..Default::default()
        };
        let response = serde_json::to_value(ScrapeResponseDto {
            success: true,
            data: doc,
        })
        .expect("serialize scrape response");
        assert_eq!(response["data"]["rawHtml"], "<h1>hi</h1>");
        assert_eq!(
            response["data"]["metadata"]["sourceURL"],
            "https://example.com"
        );
        assert_eq!(response["data"]["metadata"]["statusCode"], 200);
        assert!(response["data"].get("html").is_none());

        let started = serde_json::to_value(JobStartedDto {
            success: true,
            id: "job-1".into(),
            url: None,
            invalid_urls: Some(vec!["not a url".into()]),
        })
        .expect("serialize job started");
        assert_eq!(started["invalidURLs"][0], "not a url");
        assert!(started.get("url").is_none());

        let status = serde_json::to_value(JobStatusDto {
            success: true,
            status: "completed".into(),
            credits_used: 3,
            expires_at: Some("2026-01-01T00:00:00Z".into()),
            ..Default::default()
        })
        .expect("serialize job status");
        assert_eq!(status["creditsUsed"], 3);
        assert_eq!(status["expiresAt"], "2026-01-01T00:00:00Z");
        assert_eq!(status["total"], 0);
        assert!(status.get("next").is_none());

        let extract = serde_json::to_value(ExtractStatusDto {
            success: true,
            status: "processing".into(),
            ..Default::default()
        })
        .expect("serialize extract status");
        assert!(extract.get("expiresAt").is_none());

        let map = serde_json::to_value(MapResponseDto {
            success: true,
            links: vec![MapLinkDto {
                url: "https://example.com".into(),
                title: None,
                description: None,
            }],
        })
        .expect("serialize map response");
        assert_eq!(map["links"][0]["url"], "https://example.com");
        assert!(map["links"][0].get("title").is_none());

        let error = serde_json::to_value(ErrorDto::new("Not supported by Furrowly: /nope"))
            .expect("serialize error");
        assert_eq!(
            error,
            json!({"success": false, "error": "Not supported by Furrowly: /nope"})
        );
    }

    #[test]
    fn webhook_accepts_string_or_object() {
        let crawl: CrawlRequestDto = serde_json::from_value(json!({
            "url": "https://example.com",
            "webhook": "https://hooks.example.com/furrowly"
        }))
        .expect("crawl request");
        let webhook = crawl.webhook.expect("webhook");
        assert_eq!(webhook.url, "https://hooks.example.com/furrowly");
        assert!(webhook.headers.is_none());

        let crawl: CrawlRequestDto = serde_json::from_value(json!({
            "url": "https://example.com",
            "webhook": {
                "url": "https://hooks.example.com/furrowly",
                "headers": {"X-Token": "secret"},
                "metadata": {"run": 1},
                "events": ["completed", "failed"]
            }
        }))
        .expect("crawl request");
        let webhook = crawl.webhook.expect("webhook");
        assert_eq!(
            webhook.headers.expect("headers")["X-Token"],
            "secret".to_string()
        );
        assert_eq!(webhook.metadata.expect("metadata")["run"], 1);
        assert_eq!(
            webhook.events.expect("events"),
            vec!["completed".to_string(), "failed".to_string()]
        );
    }

    #[test]
    fn hostile_bodies_error_without_panicking() {
        assert!(serde_json::from_value::<ScrapeRequestDto>(json!({"proxy": "stealth"})).is_err());
        assert!(
            serde_json::from_value::<ScrapeRequestDto>(
                json!({"url": "https://example.com", "formats": [7]})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ScrapeRequestDto>(
                json!({"url": "https://example.com", "formats": [{"fullPage": true}]})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ScrapeRequestDto>(
                json!({"url": "https://example.com", "actions": [{"type": "click"}]})
            )
            .is_err()
        );

        let deep = format!("{}1{}", "{\"a\":".repeat(200), "}".repeat(200));
        let body = format!(r#"{{"url":"https://example.com","future":{deep}}}"#);
        assert!(serde_json::from_str::<ScrapeRequestDto>(&body).is_err());
    }
}
