//! Browser-extension endpoints: `POST /api/v1/index` and `POST /api/v1/visit`.
//!
//! Both sit behind the full guard (token required; extension origins accepted) with a 16 KiB
//! body limit. Errors are `{"error": …}` with fixed or `EngineError::public_message` text.
//! Nothing here changes settings or clears data: cache management stays on the local IPC.

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use furrowly_api::proto::{IndexOutcome, IndexOutcomeDto};
use furrowly_core::engine::IndexOutcome as CoreOutcome;
use furrowly_core::urlnorm::canonicalize;
use serde::Deserialize;
use serde_json::json;

use crate::firecrawl::v2::{Fail, engine_fail};
use crate::{ApiState, Family, SMALL_BODY_LIMIT, error_response};

/// Longest skip reason passed back.
const MAX_REASON: usize = 200;

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/api/v1/index", post(index))
        .route("/api/v1/visit", post(visit))
        .layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT))
}

#[derive(Deserialize)]
struct UrlBody {
    url: String,
}

fn fail(status: StatusCode, msg: &str) -> Response {
    error_response(Family::Native, status, msg)
}

/// The `url` of a `{"url": …}` body, or the status and fixed text to answer with.
fn url_body(body: Result<Bytes, BytesRejection>) -> Result<String, (StatusCode, &'static str)> {
    let bytes = body.map_err(|r| match r.status() {
        StatusCode::PAYLOAD_TOO_LARGE => (r.status(), "request body too large"),
        status => (status, "request body rejected"),
    })?;
    serde_json::from_slice::<UrlBody>(&bytes)
        .map(|b| b.url)
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                r#"request body must be {"url": "<http(s) URL>"}"#,
            )
        })
}

async fn index(State(st): State<ApiState>, body: Result<Bytes, BytesRejection>) -> Response {
    let url = match url_body(body) {
        Ok(url) => url,
        Err((status, msg)) => return fail(status, msg),
    };
    match st.engine.index_url(&url).await {
        Ok(outcome) => Json(dto(&outcome)).into_response(),
        Err(e) => {
            let Fail(status, msg) = engine_fail(&e);
            fail(status, &msg)
        }
    }
}

/// A page the user opened in the browser: indexed in the background, answered at once.
/// The engine's URL and fetch policy (no private or loopback targets) applies as for any index.
async fn visit(State(st): State<ApiState>, body: Result<Bytes, BytesRejection>) -> Response {
    if !st.engine.settings().browsing_integration {
        return fail(StatusCode::FORBIDDEN, "browsing integration is off");
    }
    let url = match url_body(body) {
        Ok(url) => url,
        Err((status, msg)) => return fail(status, msg),
    };
    match canonicalize(&url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => {}
        _ => {
            return fail(
                StatusCode::BAD_REQUEST,
                "only http and https URLs are indexed",
            );
        }
    }
    let engine = st.engine.clone();
    tokio::spawn(async move {
        // The caller is gone; a refusal or fetch failure is not worth reporting anywhere.
        let _ = engine.index_url(&url).await;
    });
    (StatusCode::ACCEPTED, Json(json!({"accepted": true}))).into_response()
}

fn dto(outcome: &CoreOutcome) -> IndexOutcomeDto {
    match outcome {
        CoreOutcome::Indexed => IndexOutcomeDto {
            outcome: IndexOutcome::Indexed,
            reason: None,
        },
        CoreOutcome::Skipped(reason) => IndexOutcomeDto {
            outcome: IndexOutcome::Skipped,
            // Control characters out, length capped: same rule as the IPC dispatcher.
            reason: Some(
                reason
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .take(MAX_REASON)
                    .collect(),
            ),
        },
        CoreOutcome::Disabled => IndexOutcomeDto {
            outcome: IndexOutcome::Disabled,
            reason: None,
        },
    }
}
