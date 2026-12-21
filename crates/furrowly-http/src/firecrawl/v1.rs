//! Firecrawl v1 compatibility routes: thin mappers onto the v2 handlers, with v1's string
//! formats, string map links, `maxDepth` and status shape. No behavior of its own.

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path, RawQuery, State};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::dto::{CrawlRequestDto, FormatSpec, ScrapeRequestDto, ScrapeResponseDto};
use super::jobs::{self, Which};
use super::v2::{self, Fail, decode, json_object};
use crate::ApiState;
use crate::policy::untrusted;
use crate::team::{Base, Who, with_target};

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/v1/scrape", post(scrape))
        .route("/v1/map", post(map))
        .route("/v1/crawl", post(start_crawl))
        .route("/v1/crawl/{id}", get(crawl_status).delete(crawl_cancel))
        .route("/v1/crawl/{id}/errors", get(crawl_errors))
}

/// v1 `jsonOptions`: the schema and prompt of the `extract`/`json` format.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct JsonOptions {
    schema: Option<Value>,
    prompt: Option<String>,
}

fn rename(o: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(v) = o.remove(from) {
        o.insert(to.to_owned(), v);
    }
}

/// Points the links a v1 client follows at the v1 route.
fn v1_links(v: &mut Value) {
    let Some(o) = v.as_object_mut() else {
        return;
    };
    for key in ["url", "next"] {
        if let Some(Value::String(s)) = o.get_mut(key) {
            *s = s.replace("/v2/crawl/", "/v1/crawl/");
        }
    }
}

async fn scrape(
    State(st): State<ApiState>,
    Who(caller): Who,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let mut v = json_object(body)?;
    let json_options = match v.as_object_mut().and_then(|o| o.remove("jsonOptions")) {
        Some(raw @ Value::Object(_)) => Some(decode::<JsonOptions>(raw)?),
        _ => None,
    };
    let mut req: ScrapeRequestDto = decode(v)?;
    // v1 names structured extraction `extract` (or `json`); both carry `jsonOptions`.
    for format in &mut req.opts.formats {
        let structured = matches!(format, FormatSpec::Json { .. })
            || matches!(format, FormatSpec::Other(name) if name.as_str() == "extract");
        if structured {
            *format = FormatSpec::Json {
                schema: json_options.as_ref().and_then(|o| o.schema.clone()),
                prompt: json_options.as_ref().and_then(|o| o.prompt.clone()),
            };
        }
    }
    let data = v2::scrape_document(&st.engine, &req.url, &req.opts, &caller).await?;
    Ok(untrusted(Json(ScrapeResponseDto {
        success: true,
        data,
    })))
}

async fn map(
    State(st): State<ApiState>,
    Who(caller): Who,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let mut v = json_object(body)?;
    if let Value::Object(o) = &mut v {
        let only = o
            .remove("sitemapOnly")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let skip = o
            .remove("ignoreSitemap")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        if only || skip {
            o.insert("sitemap".into(), json!(if only { "only" } else { "skip" }));
        }
    }
    let links: Vec<String> = v2::map_links(&st, v, &caller)
        .await?
        .into_iter()
        .map(|l| l.url)
        .collect();
    Ok(untrusted(Json(json!({"success": true, "links": links}))))
}

async fn start_crawl(
    State(st): State<ApiState>,
    Who(caller): Who,
    Base(base): Base,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let mut v = json_object(body)?;
    if let Value::Object(o) = &mut v {
        rename(o, "maxDepth", "maxDiscoveryDepth");
        rename(o, "allowBackwardLinks", "crawlEntireDomain");
        if o.remove("ignoreSitemap").and_then(|b| b.as_bool()) == Some(true) {
            o.insert("sitemap".into(), json!("skip"));
        }
    }
    let req: CrawlRequestDto = decode(v)?;
    let url = req.url.clone();
    let resp = match jobs::crawl_json(&st, req, &caller, &base).await {
        Ok(mut started) => {
            v1_links(&mut started);
            untrusted(Json(started))
        }
        Err(fail) => fail.into_response(),
    };
    Ok(with_target(resp, Some(&url)))
}

async fn crawl_status(
    State(st): State<ApiState>,
    Who(caller): Who,
    Base(base): Base,
    Path(id): Path<String>,
    RawQuery(q): RawQuery,
) -> Result<Response, Fail> {
    let mut v = jobs::status_json(&st, &id, Which::Crawl, q.as_deref(), &caller, &base).await?;
    if let Value::Object(o) = &mut v {
        // v1 has no job timing fields.
        for key in ["createdAt", "completedAt", "duration"] {
            o.remove(key);
        }
    }
    v1_links(&mut v);
    Ok(untrusted(Json(v)))
}

async fn crawl_cancel(
    State(st): State<ApiState>,
    Who(caller): Who,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    let resp = jobs::cancel(&st, &id, Which::Crawl, &caller).await?;
    Ok(untrusted(resp))
}

/// The same body as v2's: `{errors: [{id, timestamp, url, error}], robotsBlocked}`.
async fn crawl_errors(
    State(st): State<ApiState>,
    Who(caller): Who,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    jobs::errors(st, id, Which::Crawl, &caller).await
}
