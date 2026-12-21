//! Native `/api/v1/tools` routes: the same tool specs and dispatcher MCP uses.
//!
//! These routes are merged by `router` into the `Router` passed to `router_with`, so the
//! guard (Host, Origin, token) covers them. Unknown tools are 404, bad arguments 400 and
//! failed tool runs 502, always with a `{"error": …}` body built from fixed or
//! `EngineError::public_message` text. Every result except a page-free one (counts, a closed
//! session) also sets `X-Furrowly-Content: untrusted`.

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use furrowly_core::tools::{ToolContent, ToolError, call_tool_as, tool_specs};
use furrowly_core::types::{Caller, tool_scope};
use serde_json::{Value, json};

use crate::team::{Who, with_target};
use crate::{ApiState, Family, error_response};

/// Tools whose whole result is counts or a closed flag, never text from a page.
const PAGE_FREE_TOOLS: [&str; 2] = ["index_status", "browser_close"];

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/api/v1/tools", get(list))
        .route("/api/v1/tools/{name}", post(call))
}

/// Every tool for the local user; on the team listener only those the key's scope allows.
async fn list(Who(caller): Who) -> Json<Value> {
    let tools: Vec<Value> = tool_specs()
        .into_iter()
        .filter(|spec| !caller.remote || tool_scope(spec.name).is_some_and(|s| caller.scope >= s))
        .map(|spec| {
            json!({
                "name": spec.name,
                "description": spec.description,
                "input_schema": spec.input_schema,
            })
        })
        .collect();
    Json(Value::Array(tools))
}

async fn call(
    State(st): State<ApiState>,
    Who(caller): Who,
    Path(name): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(rejection) => {
            return error_response(Family::Native, rejection.status(), &rejection.body_text());
        }
    };
    let args = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(args) => args,
            Err(_) => {
                return error_response(
                    Family::Native,
                    StatusCode::BAD_REQUEST,
                    "request body is not valid JSON",
                );
            }
        }
    };
    let url = args.get("url").and_then(Value::as_str).map(str::to_owned);
    let response = run(&st, &name, args, &caller).await;
    with_target(response, url.as_deref())
}

async fn run(st: &ApiState, name: &str, args: Value, caller: &Caller) -> Response {
    match call_tool_as(&st.engine, name, args, caller).await {
        Ok(output) => {
            // Page text sits in labelled blocks, but the metadata of most tools carries
            // page-derived text too (titles, domains, notices): only these two never do.
            let untrusted = output.content.len() > 1 || !PAGE_FREE_TOOLS.contains(&name);
            let content: Vec<Value> = output
                .content
                .into_iter()
                .map(|item| match item {
                    ToolContent::Text(text) => json!({"type": "text", "text": text}),
                    ToolContent::Image { mime, base64 } => {
                        json!({"type": "image", "mimeType": mime, "data": base64})
                    }
                })
                .collect();
            let body = json!({"content": content, "structured": output.structured});
            let mut response = Json(body).into_response();
            if untrusted {
                response
                    .headers_mut()
                    .insert("x-furrowly-content", HeaderValue::from_static("untrusted"));
            }
            response
        }
        Err(ToolError::UnknownTool(name)) => error_response(
            Family::Native,
            StatusCode::NOT_FOUND,
            &format!("unknown tool: {name}"),
        ),
        Err(ToolError::InvalidArgs(message)) => {
            error_response(Family::Native, StatusCode::BAD_REQUEST, &message)
        }
        Err(ToolError::Failed(message)) => {
            error_response(Family::Native, StatusCode::BAD_GATEWAY, &message)
        }
        Err(ToolError::Forbidden(message)) => {
            error_response(Family::Native, StatusCode::FORBIDDEN, &message)
        }
        Err(ToolError::RateLimited(message)) => {
            error_response(Family::Native, StatusCode::TOO_MANY_REQUESTS, &message)
        }
        // Frozen as a failed run (502, same text); `kind` is the additive not-found signal.
        Err(ToolError::NotFound(message)) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": message, "kind": "not_found"})),
        )
            .into_response(),
    }
}
