//! Browser-extension endpoints: `POST /api/v1/index` and `POST /api/v1/visit`.
//!
//! Both sit behind the full guard (token required; extension origins accepted) with a 16 KiB
//! body limit. Errors are `{"error": …}` with fixed or `EngineError::public_message` text.
//! Nothing here changes settings or clears data: cache management stays on the local IPC.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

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
use tokio::sync::Semaphore;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::firecrawl::v2::{Fail, engine_fail};
use crate::{ApiState, Busy, Family, SMALL_BODY_LIMIT, error_response};

/// Longest skip reason passed back.
const MAX_REASON: usize = 200;
/// Visits indexed at once; more are refused with 429 until one finishes.
pub const MAX_PENDING_VISITS: usize = 4;

/// Background visit indexing for one router: a bounded number of tasks, one per URL, all
/// cancelled once the router (every clone the server holds) is dropped, i.e. on shutdown.
struct Visits {
    permits: Arc<Semaphore>,
    pending: Arc<Mutex<HashSet<String>>>,
    stop: CancellationToken,
    _cancel_on_drop: DropGuard,
}

impl Visits {
    fn new() -> Visits {
        let stop = CancellationToken::new();
        Visits {
            permits: Arc::new(Semaphore::new(MAX_PENDING_VISITS)),
            pending: Arc::new(Mutex::new(HashSet::new())),
            _cancel_on_drop: stop.clone().drop_guard(),
            stop,
        }
    }
}

/// Removes a URL from the pending set when its task ends, however it ends.
struct Pending(Arc<Mutex<HashSet<String>>>, String);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.1);
    }
}

pub fn routes() -> Router<ApiState> {
    let visits = Arc::new(Visits::new());
    Router::new()
        .route("/api/v1/index", post(index))
        .route(
            "/api/v1/visit",
            post(
                move |st: State<ApiState>, body: Result<Bytes, BytesRejection>| {
                    visit(st, Arc::clone(&visits), body)
                },
            ),
        )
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
            let Fail(status, msg) = engine_fail(&e, false);
            fail(status, &msg)
        }
    }
}

/// A page the user opened in the browser: indexed in the background, answered at once.
/// The engine's URL and fetch policy (no private or loopback targets) applies as for any index.
/// A URL already pending is not fetched twice; with [`MAX_PENDING_VISITS`] pending, 429.
async fn visit(
    State(st): State<ApiState>,
    visits: Arc<Visits>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if !st.engine.settings().browsing_integration {
        return fail(StatusCode::FORBIDDEN, "browsing integration is off");
    }
    let url = match url_body(body) {
        Ok(url) => url,
        Err((status, msg)) => return fail(status, msg),
    };
    let key = match canonicalize(&url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u.to_string(),
        _ => {
            return fail(
                StatusCode::BAD_REQUEST,
                "only http and https URLs are indexed",
            );
        }
    };
    match st.engine.prefs().await {
        Ok(prefs)
            if canonicalize(&url)
                .ok()
                .is_some_and(|url| prefs.is_excluded_url(&url)) =>
        {
            return fail(StatusCode::FORBIDDEN, furrowly_core::engine::EXCLUDED_TEXT);
        }
        Err(e) => {
            let Fail(status, msg) = engine_fail(&e, false);
            return fail(status, &msg);
        }
        _ => {}
    }
    let accepted = (StatusCode::ACCEPTED, Json(json!({"accepted": true})));
    let pending = {
        let mut set = visits
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if set.contains(&key) {
            return accepted.into_response();
        }
        let Ok(permit) = Arc::clone(&visits.permits).try_acquire_owned() else {
            return fail(StatusCode::TOO_MANY_REQUESTS, "too many pending visits");
        };
        set.insert(key.clone());
        (permit, Pending(Arc::clone(&visits.pending), key))
    };
    // The task counts as a request in flight, so an idle-exiting host waits for it.
    let busy = st.hook.clone().map(Busy::start);
    let (engine, stop) = (st.engine.clone(), visits.stop.clone());
    tokio::spawn(async move {
        let _held = (pending, busy);
        tokio::select! {
            () = stop.cancelled() => {}
            // The caller is gone; a refusal or fetch failure is not worth reporting anywhere.
            _ = engine.index_url(&url) => {}
        }
    });
    accepted.into_response()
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
