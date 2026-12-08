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
use furrowly_core::tools::{ToolContent, ToolError, call_tool, tool_specs};
use serde_json::{Value, json};

use crate::{ApiState, Family, error_response};

/// Tools whose whole result is counts or a closed flag, never text from a page.
const PAGE_FREE_TOOLS: [&str; 2] = ["index_status", "browser_close"];

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/api/v1/tools", get(list))
        .route("/api/v1/tools/{name}", post(call))
}

async fn list() -> Json<Value> {
    let tools: Vec<Value> = tool_specs()
        .into_iter()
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
    match call_tool(&st.engine, &name, args).await {
        Ok(output) => {
            // Page text sits in labelled blocks, but the metadata of most tools carries
            // page-derived text too (titles, domains, notices): only these two never do.
            let untrusted = output.content.len() > 1 || !PAGE_FREE_TOOLS.contains(&name.as_str());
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
    }
}
