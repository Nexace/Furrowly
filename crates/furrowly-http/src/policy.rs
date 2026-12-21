//! Shared HTTP response policy used by native, Tavily, Firecrawl v1/v2, extension and page
//! routes. Centralizes untrusted-content labelling, JSON sanitization, notice redaction, and
//! core-to-HTTP error mapping so cross-cutting rules live in one place.

use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use furrowly_core::browser::BrowserError;
use furrowly_core::engine::{EngineError, public_notice_for};
use furrowly_core::fetch::FetchError;
use furrowly_core::research::sanitize;
use furrowly_core::tools::ToolError;
use serde_json::{Value, json};

use crate::{Family, error_response};

pub(crate) const UNTRUSTED_HEADER: &str = "x-furrowly-content";
pub(crate) const UNTRUSTED_VALUE: &str = "untrusted";

/// Marks a response whose body contains page-derived (or LLM-derived from pages) content.
pub(crate) fn untrusted(r: impl IntoResponse) -> Response {
    untrusted_if(r, true)
}

/// Conditionally attaches `X-Furrowly-Content: untrusted` to a response.
pub(crate) fn untrusted_if(r: impl IntoResponse, is_untrusted: bool) -> Response {
    let mut r = r.into_response();
    if is_untrusted {
        r.headers_mut()
            .insert(UNTRUSTED_HEADER, HeaderValue::from_static(UNTRUSTED_VALUE));
    }
    r
}

/// Applies [`sanitize`] to every string in `v` (stored job documents, LLM extraction output)
/// so page text never carries control, bidi or invisible characters to an agent.
pub(crate) fn sanitize_json(v: &mut Value) {
    match v {
        Value::String(s) => *s = sanitize(s),
        Value::Array(a) => a.iter_mut().for_each(sanitize_json),
        Value::Object(o) => o.values_mut().for_each(sanitize_json),
        _ => {}
    }
}

/// Redacts URLs, blocked-request targets and (when `remote`) exclusion-list text from notices,
/// preserving first-seen order without duplicates.
pub(crate) fn public_notices(remote: bool, notices: &[String]) -> Vec<String> {
    let mut public: Vec<String> = Vec::new();
    for notice in notices {
        let notice = public_notice_for(remote, notice);
        if !public.contains(&notice) {
            public.push(notice);
        }
    }
    public
}

/// Maps an [`EngineError`] to its HTTP status and caller-safe text.
///
/// 400 for caller mistakes and policy refusals, 503 when every browser session is busy,
/// 502 for upstream fetch/unusable-page failures, and 500 otherwise. The returned message is
/// always [`EngineError::public_message_for`] so remote callers never learn the exclusion list.
pub(crate) fn engine_error(e: &EngineError, remote: bool) -> (StatusCode, String) {
    // Callers only see the public text; the operator log (stderr) keeps the real cause.
    if matches!(e, EngineError::Browser(_)) {
        eprintln!("furrowly: browser request failed: {e}");
    }
    let status = match e {
        EngineError::Url(_)
        | EngineError::Refused(_)
        | EngineError::Unsupported(_)
        | EngineError::InvalidFilter(_)
        | EngineError::Shape(_)
        | EngineError::Extract(_)
        | EngineError::Fetch(FetchError::Blocked(_))
        | EngineError::Browser(
            BrowserError::BadProfileName
            | BrowserError::NamedProfileDevToolsRefused
            | BrowserError::UnknownProfile
            | BrowserError::Blocked(_)
            | BrowserError::Refused(_)
            | BrowserError::ProfileInUse(_),
        ) => StatusCode::BAD_REQUEST,
        // Every browser session is taken: the caller may retry. Other limits (actions, page
        // loads, screenshot size) are not transient.
        EngineError::Browser(BrowserError::LimitReached("browser sessions" | "sessions")) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        // A page that arrived but cannot be used (shell, wall, empty) is the upstream's.
        EngineError::Fetch(_) | EngineError::Unusable(_) => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, e.public_message_for(remote))
}

/// Maps a [`ToolError`] from `furrowly_core::tools::call_tool_as` to the native HTTP error
/// response, preserving frozen status codes and the additive `kind: "not_found"` field.
pub(crate) fn tool_error_response(error: ToolError) -> Response {
    match error {
        ToolError::UnknownTool(name) => error_response(
            Family::Native,
            StatusCode::NOT_FOUND,
            &format!("unknown tool: {name}"),
        ),
        ToolError::InvalidArgs(message) => {
            error_response(Family::Native, StatusCode::BAD_REQUEST, &message)
        }
        ToolError::Failed(message) => {
            error_response(Family::Native, StatusCode::BAD_GATEWAY, &message)
        }
        ToolError::Forbidden(message) => {
            error_response(Family::Native, StatusCode::FORBIDDEN, &message)
        }
        ToolError::RateLimited(message) => {
            error_response(Family::Native, StatusCode::TOO_MANY_REQUESTS, &message)
        }
        // Frozen as a failed run (502, same text); `kind` is the additive not-found signal.
        ToolError::NotFound(message) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": message, "kind": "not_found"})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use furrowly_core::engine::{EXCLUDED_TEXT, REMOTE_POLICY_REFUSAL};

    #[test]
    fn only_a_full_browser_pool_is_503() {
        let status = |what| {
            engine_error(
                &EngineError::Browser(BrowserError::LimitReached(what)),
                true,
            )
            .0
        };
        assert_eq!(status("browser sessions"), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(status("sessions"), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(status("actions"), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            status("screenshot larger than 5 MiB"),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn engine_error_classifies_and_redacts_for_remote() {
        assert_eq!(
            engine_error(
                &EngineError::Unusable(furrowly_core::quality::Unusable::LoginWall),
                false
            )
            .0,
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            engine_error(
                &EngineError::Fetch(FetchError::Blocked("loopback".into())),
                false
            )
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            engine_error(
                &EngineError::Url(furrowly_core::urlnorm::UrlError::Scheme("ftp".into())),
                false
            )
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            engine_error(&EngineError::Poisoned, false).0,
            StatusCode::INTERNAL_SERVER_ERROR
        );

        let excluded = EngineError::Refused(EXCLUDED_TEXT.into());
        let (owner_status, owner_msg) = engine_error(&excluded, false);
        let (remote_status, remote_msg) = engine_error(&excluded, true);
        assert_eq!(owner_status, StatusCode::BAD_REQUEST);
        assert_eq!(remote_status, StatusCode::BAD_REQUEST);
        assert!(owner_msg.contains(EXCLUDED_TEXT), "{owner_msg}");
        assert_eq!(remote_msg, REMOTE_POLICY_REFUSAL);
    }

    #[test]
    fn untrusted_header_respects_flag() {
        let marked = untrusted("ok");
        assert_eq!(marked.headers()[UNTRUSTED_HEADER], UNTRUSTED_VALUE);
        let clean = untrusted_if("ok", false);
        assert!(clean.headers().get(UNTRUSTED_HEADER).is_none());
    }

    #[test]
    fn sanitize_json_cleans_nested_strings() {
        let mut value = json!({
            "a": "hi\u{202e}there",
            "b": ["\u{0007}ok", {"c": "x\u{200b}y"}],
            "n": 7,
        });
        sanitize_json(&mut value);
        assert_eq!(value["a"], "hithere");
        assert_eq!(value["b"][0], "ok");
        assert_eq!(value["b"][1]["c"], "xy");
        assert_eq!(value["n"], 7);
    }

    #[test]
    fn public_notices_dedupes_redacts_urls_and_hides_exclusions() {
        let notices = vec![
            "blocked request to http://10.0.0.1/secret?k=v (private or local address)".to_owned(),
            "blocked request to http://evil.example/x (scheme)".to_owned(),
            format!("skipped: {EXCLUDED_TEXT}"),
            "see https://evil.example/p".to_owned(),
            "searxng: rate limited".to_owned(),
        ];
        let local = public_notices(false, &notices);
        assert_eq!(
            local,
            vec![
                "the page made a request that was blocked",
                &format!("skipped: {EXCLUDED_TEXT}"),
                "see [url]",
                "searxng: rate limited",
            ]
        );
        let remote = public_notices(true, &notices);
        assert_eq!(
            remote,
            vec![
                "the page made a request that was blocked",
                REMOTE_POLICY_REFUSAL,
                "see [url]",
                "searxng: rate limited",
            ]
        );
    }

    #[tokio::test]
    async fn tool_error_response_preserves_native_contract() {
        for (err, want_status, want_kind) in [
            (
                ToolError::UnknownTool("x".into()),
                StatusCode::NOT_FOUND,
                None,
            ),
            (
                ToolError::InvalidArgs("bad".into()),
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                ToolError::Failed("boom".into()),
                StatusCode::BAD_GATEWAY,
                None,
            ),
            (
                ToolError::Forbidden("no".into()),
                StatusCode::FORBIDDEN,
                None,
            ),
            (
                ToolError::RateLimited("slow".into()),
                StatusCode::TOO_MANY_REQUESTS,
                None,
            ),
            (
                ToolError::NotFound("gone".into()),
                StatusCode::BAD_GATEWAY,
                Some("not_found"),
            ),
        ] {
            let resp = tool_error_response(err);
            assert_eq!(resp.status(), want_status);
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(body["error"].is_string());
            assert_eq!(body.get("kind").and_then(Value::as_str), want_kind);
        }
    }
}
