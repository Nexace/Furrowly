//! Team administration on the loopback listener only (local token): list and revoke keys,
//! read the audit log. Never mounted on the team listener.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use furrowly_core::types::AUDIT_LIMIT;
use serde_json::json;

use crate::{ApiState, Family, error_response};

const DEFAULT_AUDIT_LIMIT: usize = 100;

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/api/v1/admin/keys", get(keys))
        .route("/api/v1/admin/keys/{id}/revoke", post(revoke))
        .route("/api/v1/admin/audit", get(audit))
}

fn fail(status: StatusCode, msg: &str) -> Response {
    error_response(Family::Native, status, msg)
}

fn internal() -> Response {
    fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

async fn keys(State(st): State<ApiState>) -> Response {
    match st.engine.list_api_keys().await {
        Ok(keys) => Json(keys).into_response(),
        Err(_) => internal(),
    }
}

/// Key ids are 8 characters of lowercase base32; anything else never reaches the store.
fn is_key_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7'))
}

async fn revoke(State(st): State<ApiState>, Path(id): Path<String>) -> Response {
    if !is_key_id(&id) {
        return fail(StatusCode::NOT_FOUND, "no such live key");
    }
    match st.engine.revoke_api_key(id).await {
        Ok(true) => Json(json!({"revoked": true})).into_response(),
        Ok(false) => fail(StatusCode::NOT_FOUND, "no such live key"),
        Err(_) => internal(),
    }
}

/// `?since=<unix seconds>&limit=<1..=1000>`, both optional.
async fn audit(State(st): State<ApiState>, uri: Uri) -> Response {
    let (mut since, mut limit) = (0i64, DEFAULT_AUDIT_LIMIT);
    for (k, v) in form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        match &*k {
            "since" => match v.parse() {
                Ok(n) => since = n,
                Err(_) => return fail(StatusCode::BAD_REQUEST, "since must be unix seconds"),
            },
            "limit" => match v.parse() {
                Ok(n) if (1..=AUDIT_LIMIT).contains(&n) => limit = n,
                _ => {
                    return fail(
                        StatusCode::BAD_REQUEST,
                        &format!("limit must be between 1 and {AUDIT_LIMIT}"),
                    );
                }
            },
            _ => {}
        }
    }
    match st.engine.audit_since(since, limit).await {
        Ok(rows) => Json(rows).into_response(),
        Err(_) => internal(),
    }
}
