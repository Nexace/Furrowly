//! `map` and `extract` commands, and the search/fetch flag handling.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::NaiveDate;
use clap::ValueEnum;
use furrowly_core::answer::{ANSWER_HEADER, Answer, AnswerDepth};
use furrowly_core::browser::WaitFor;
use furrowly_core::engine::{Engine, Mode, SearchRequest, SearchResponse};
use furrowly_core::extract::strip_markdown;
use furrowly_core::filters::{Category, SearchFilters};
use furrowly_core::map::MapOptions;
use furrowly_core::merge::{Origin, SearchResult};
use furrowly_core::scrape::{Formats, RenderMode, ScrapeOptions, ScreenshotOpts};
use furrowly_core::structured::extract::{ExtractRequest, ExtractTargets, MAX_EXTRACT_URLS};
use furrowly_core::structured::jschema::ExtractSchema;
use serde_json::{Value, json};

use crate::docs_pack::clean_block;
use crate::manage::clean;
use crate::{Format, UsageError, age, age_span, print_index_outcome};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RenderArg {
    Auto,
    Never,
    Always,
}

impl From<RenderArg> for RenderMode {
    fn from(value: RenderArg) -> Self {
        match value {
            RenderArg::Auto => RenderMode::Auto,
            RenderArg::Never => RenderMode::Never,
            RenderArg::Always => RenderMode::Always,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CategoryArg {
    General,
    News,
    Papers,
    Code,
}

impl From<CategoryArg> for Category {
    fn from(value: CategoryArg) -> Self {
        match value {
            CategoryArg::General => Category::General,
            CategoryArg::News => Category::News,
            CategoryArg::Papers => Category::Papers,
            CategoryArg::Code => Category::Code,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AnswerArg {
    Basic,
    Advanced,
}

impl From<AnswerArg> for AnswerDepth {
    fn from(value: AnswerArg) -> Self {
        match value {
            AnswerArg::Basic => AnswerDepth::Basic,
            AnswerArg::Advanced => AnswerDepth::Advanced,
        }
    }
}

/// The filter flags of `search`, built in `main` and validated by the core.
pub struct SearchOptions {
    pub sites: Vec<String>,
    pub exclude_sites: Vec<String>,
    pub days: Option<u32>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub lang: Option<String>,
    pub country: Option<String>,
    pub category: Option<Category>,
    pub answer: Option<AnswerDepth>,
}

pub async fn search(
    engine: &Engine,
    query: &str,
    mode: Mode,
    limit: usize,
    json: bool,
    options: SearchOptions,
) -> Result<()> {
    let filters = SearchFilters {
        include_domains: options.sites,
        exclude_domains: options.exclude_sites,
        recency_days: options.days,
        date_from: options
            .from
            .as_deref()
            .map(|text| date_arg("--from", text))
            .transpose()?,
        date_to: options
            .to
            .as_deref()
            .map(|text| date_arg("--to", text))
            .transpose()?,
        language: options.lang,
        country: options.country,
        category: options.category,
        sources: Vec::new(),
    };
    // Validate here, so a bad flag is a usage error (exit 2) rather than an engine error.
    let filters = filters
        .normalized()
        .map_err(|error| UsageError(error.to_string()))?;
    let mut response = engine
        .search(SearchRequest::new(query, mode, limit).with_filters(&filters))
        .await?;
    // Nothing reaches the LLM unless `--answer` was given. A local run may index Advanced fetches.
    let mut answer = None;
    if let Some(depth) = options.answer {
        let (found, notices) = engine
            .answer(query, &response.results, depth, true)
            .await
            .unwrap_or_else(|e| {
                (
                    None,
                    vec![format!("answer skipped: {}", e.public_message())],
                )
            });
        response.notices.extend(notices);
        answer = found;
    }
    if json {
        let mut value = serde_json::to_value(&response)?;
        if let (Some(answer), Some(map)) = (&answer, value.as_object_mut()) {
            let mut object = serde_json::to_value(answer)?;
            object["untrusted"] = json!(true);
            object["label"] = json!(ANSWER_HEADER);
            map.insert("answer".to_owned(), object);
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print_search(&response, answer.as_ref());
    }
    Ok(())
}

fn date_arg(flag: &str, text: &str) -> Result<NaiveDate, UsageError> {
    NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d")
        .map_err(|_| UsageError(format!("invalid {flag} {text:?}: use YYYY-MM-DD")))
}

pub fn wait_for_arg(text: &str) -> Result<WaitFor, UsageError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(UsageError(
            "--wait-for needs milliseconds or a CSS selector".to_owned(),
        ));
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        let ms = text
            .parse()
            .map_err(|_| UsageError(format!("invalid --wait-for {text:?}")))?;
        Ok(WaitFor::Ms(ms))
    } else {
        Ok(WaitFor::Selector(text.to_owned()))
    }
}

pub async fn fetch(
    engine: &Engine,
    url: &str,
    format: Format,
    no_index: bool,
    render: RenderMode,
    wait_for: Option<WaitFor>,
    screenshot: Option<&Path>,
) -> Result<()> {
    // The plain path keeps the Phase 1 behavior; the render pipeline handles Auto/Always and
    // explicit wait/screenshot flags.
    let rendered = render != RenderMode::Never || wait_for.is_some() || screenshot.is_some();
    if !rendered {
        let output = engine.fetch_page(url, !no_index).await?;
        match format {
            Format::Json => println!("{}", serde_json::to_string_pretty(&output)?),
            Format::Md => println!("{}", clean_block(&output.markdown)),
            Format::Text => println!("{}", clean_block(&strip_markdown(&output.markdown))),
        }
        if format != Format::Json {
            print_index_outcome(&output.indexed);
        }
        return Ok(());
    }
    let options = ScrapeOptions {
        formats: Formats {
            screenshot: screenshot.map(|_| ScreenshotOpts { full_page: false }),
            ..Formats::default()
        },
        render,
        wait_for,
        index: !no_index,
        allow_stale: true,
        ..ScrapeOptions::default()
    };
    let output = engine.scrape(url, &options).await?;
    for notice in &output.notices {
        eprintln!("notice: {}", clean(notice));
    }
    if let Some(path) = screenshot {
        let Some(shot) = output.screenshots.first() else {
            anyhow::bail!("the browser returned no screenshot");
        };
        write_private(path, &shot.bytes)?;
    }
    match format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&output)?),
        Format::Md => println!("{}", clean_block(&output.markdown)),
        Format::Text => println!("{}", clean_block(&strip_markdown(&output.markdown))),
    }
    if format != Format::Json {
        print_index_outcome(&output.indexed);
    }
    Ok(())
}

/// A new file only, private to the user: it can hold logged-in page pixels.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::Error::from(UsageError(format!(
                "refusing to overwrite {}",
                path.display()
            )))
        } else {
            error.into()
        }
    })?;
    file.write_all(bytes)?;
    Ok(())
}

pub async fn map(
    engine: &Engine,
    url: &str,
    search: Option<String>,
    limit: usize,
    json: bool,
) -> Result<()> {
    if limit == 0 {
        return Err(UsageError("--limit must be at least 1".to_owned()).into());
    }
    let options = MapOptions {
        search,
        limit,
        ..MapOptions::default()
    };
    let result = engine.map_site(url, &options).await?;
    for notice in &result.notices {
        eprintln!("notice: {}", clean(notice));
    }
    if json {
        let links: Vec<Value> = result
            .links
            .iter()
            .map(|link| {
                json!({
                    "url": link.url.as_str(),
                    "title": link.title,
                    "description": link.description,
                })
            })
            .collect();
        let value = json!({
            "url": url,
            "links": links,
            "from_sitemaps": result.from_sitemaps,
            "from_index": result.from_index,
            "from_walk": result.from_walk,
            "notices": result.notices,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if result.links.is_empty() {
        println!("No URLs");
    }
    for link in &result.links {
        let mut line = clean(link.url.as_str());
        for text in [&link.title, &link.description].into_iter().flatten() {
            line.push_str("  ");
            line.push_str(&clean(text));
        }
        println!("{line}");
    }
    println!();
    println!(
        "{} URLs · {} from sitemaps · {} from the index · {} from the page",
        result.links.len(),
        result.from_sitemaps,
        result.from_index,
        result.from_walk
    );
    Ok(())
}

/// The `extract` flags, built in `main`.
pub struct ExtractOptions {
    pub urls: Vec<String>,
    pub query: Option<String>,
    pub schema: Option<PathBuf>,
    pub instructions: Option<String>,
    pub selectors: Vec<String>,
    pub render: RenderMode,
    pub json: bool,
}

pub async fn extract(engine: &Engine, options: ExtractOptions) -> Result<()> {
    let ExtractOptions {
        urls,
        query,
        schema,
        instructions,
        selectors,
        render,
        json,
    } = options;
    let targets = match (urls.is_empty(), query) {
        (false, None) => {
            if urls.len() > MAX_EXTRACT_URLS {
                return Err(
                    UsageError(format!("pass between 1 and {MAX_EXTRACT_URLS} URLs")).into(),
                );
            }
            ExtractTargets::Urls(urls)
        }
        (true, Some(query)) => ExtractTargets::Query(query),
        (true, None) => {
            return Err(UsageError("give at least one URL or --query".to_owned()).into());
        }
        (false, Some(_)) => {
            return Err(UsageError("give URLs or --query, not both".to_owned()).into());
        }
    };
    let schema = schema.as_deref().map(schema_arg).transpose()?;
    let mut selector_map = BTreeMap::new();
    for selector in &selectors {
        let Some((field, css)) = selector.split_once('=') else {
            return Err(invalid_selector(selector));
        };
        let (field, css) = (field.trim(), css.trim());
        if field.is_empty() || css.is_empty() {
            return Err(invalid_selector(selector));
        }
        selector_map.insert(field.to_owned(), css.to_owned());
    }
    let request = ExtractRequest {
        targets,
        schema,
        instructions,
        selectors: selector_map,
        render,
        include_subdomains: false,
        use_sitemap: false,
        index: true,
        use_llm: true,
    };
    let response = engine.extract(&request).await?;
    for notice in &response.notices {
        eprintln!("notice: {}", clean(notice));
    }
    for error in &response.errors {
        eprintln!("error: {}", clean(error));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    if let Value::Object(data) = &response.data {
        for (field, value) in data {
            println!("{}: {}", clean(field), clean_block(&value_text(value)));
        }
    }
    for page in &response.pages {
        if let Some(error) = &page.error {
            eprintln!("{}: {}", clean(page.url.as_str()), clean(error));
        }
        for candidate in &page.candidates {
            println!(
                "{} ({} tokens):",
                clean(&candidate.field),
                candidate.est_tokens
            );
            println!("{}", clean_block(&candidate.text));
        }
    }
    Ok(())
}

fn invalid_selector(selector: &str) -> anyhow::Error {
    UsageError(format!("invalid --selector {selector:?}: use FIELD=CSS")).into()
}

/// A string value as-is (page text); anything else as compact JSON.
fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn schema_arg(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path)
        .map_err(|_| UsageError(format!("cannot read the schema file {}", path.display())))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| UsageError(format!("invalid schema file {}: {error}", path.display())))?;
    ExtractSchema::parse(&value)
        .map_err(|error| UsageError(format!("invalid schema file {}: {error}", path.display())))?;
    Ok(value)
}

fn print_search(response: &SearchResponse, answer: Option<&Answer>) {
    for notice in &response.notices {
        eprintln!("notice: {}", clean(notice));
    }
    if let Some(answer) = answer {
        println!("{ANSWER_HEADER}");
        println!("{}", clean(&answer.text));
        println!();
    }
    if response.results.is_empty() {
        println!("No results");
    }
    for (index, result) in response.results.iter().enumerate() {
        if index > 0 {
            println!();
        }
        println!("{}", clean(&result.title));
        println!("{}", clean(result.url.as_str()));
        println!("{}", origin_label(result));
        println!("{}", clean(&result.snippet));
    }
    println!();
    println!("{}", coverage_line(response));
}

/// `<n> local matches · index <N> pages · newest <age> ago`, plus ` · offline` when offline.
fn coverage_line(response: &SearchResponse) -> String {
    let coverage = &response.coverage;
    let newest = coverage
        .newest_fetched_at
        .map_or_else(|| "n/a".to_owned(), |at| format!("{} ago", age_span(at)));
    let offline = if response.offline { " · offline" } else { "" };
    format!(
        "{} local matches · index {} pages · newest {newest}{offline}",
        coverage.local_matches, coverage.index_documents
    )
}

pub(crate) fn origin_label(result: &SearchResult) -> String {
    match result.origin {
        Origin::Live { provider } => format!("live · {provider}"),
        Origin::Both { .. } => "both".to_owned(),
        Origin::Local => format!("local · cached {}", age(result.fetched_at)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_file_is_private_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.jpg");
        write_private(&path, b"jpeg").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"jpeg");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let error = write_private(&path, b"new").unwrap_err();
        assert!(error.downcast_ref::<UsageError>().is_some());
        assert_eq!(std::fs::read(&path).unwrap(), b"jpeg");
    }
}
