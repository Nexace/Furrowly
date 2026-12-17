//! Request guard (Global Constraints order): Host → Origin / Sec-Fetch-Site → token.
//! Pure checks here; the middleware wiring lives in `lib.rs`.

use axum::http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HOST, ORIGIN};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use subtle::ConstantTimeEq;

/// `Host` (and an absolute-form request target, if any) must be exactly
/// `127.0.0.1:<port>` or `localhost:<port>`; hostname case-insensitive. Blocks DNS rebinding.
pub fn host_ok(headers: &HeaderMap, uri: &Uri, port: u16) -> bool {
    let ok = |s: &str| {
        let s = s.to_ascii_lowercase();
        s == format!("127.0.0.1:{port}") || s == format!("localhost:{port}")
    };
    let mut hosts = headers.get_all(HOST).iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return false;
    };
    host.to_str().is_ok_and(ok) && uri.authority().is_none_or(|a| ok(a.as_str()))
}

pub(crate) fn is_extension(origin: &str) -> bool {
    origin
        .strip_prefix("chrome-extension://")
        .or_else(|| origin.strip_prefix("moz-extension://"))
        .is_some_and(|id| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// `Some(true)` for a browser-extension Origin, `Some(false)` for none or this server's own,
/// `None` for anything else (a web page, `null`, several headers).
fn origin_kind(headers: &HeaderMap, port: u16) -> Option<bool> {
    let mut origins = headers.get_all(ORIGIN).iter();
    match (origins.next(), origins.next()) {
        (None, _) => Some(false),
        (Some(o), None) => match o.to_str() {
            Ok(o) if is_extension(o) => Some(true),
            Ok(o) if o == format!("http://127.0.0.1:{port}") => Some(false),
            Ok(o) if o == format!("http://localhost:{port}") => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// An `Origin`, if present, must be this server or a browser extension (`null` refused);
/// `Sec-Fetch-Site: cross-site|same-site` is refused unless the origin is an extension.
pub fn origin_ok(headers: &HeaderMap, port: u16) -> bool {
    let Some(extension) = origin_kind(headers, port) else {
        return false;
    };
    let cross = headers.get_all("sec-fetch-site").iter().any(|v| {
        v.as_bytes().eq_ignore_ascii_case(b"cross-site")
            || v.as_bytes().eq_ignore_ascii_case(b"same-site")
    });
    extension || !cross
}

/// Page routes: an `Origin` other than this server is refused (an extension's too: no page
/// needs one, and extension ids are not stable enough to pin), a missing one is fine, and
/// `Sec-Fetch-Site` is left to the handler (`UserInitiated`), since a link from another site
/// is a navigation.
pub fn page_origin_ok(headers: &HeaderMap, port: u16) -> bool {
    origin_kind(headers, port) == Some(false)
}

/// The pages a browser address bar opens: exactly these paths, GET only. They skip the bearer
/// check (a typed URL cannot carry one) and need the page session ([`page_session_ok`])
/// instead, except [`PUBLIC_PAGES`]. Every other method and path keeps the bearer.
pub const PAGE_ROUTES: &[&str] = &[
    "/",
    "/search",
    "/read",
    "/suggest",
    "/opensearch.xml",
    "/static/style.css",
];

/// The page routes open without a session: they hold no user data (the stylesheet the sign-in
/// page needs, and the OpenSearch description, which names only the port).
pub const PUBLIC_PAGES: &[&str] = &["/opensearch.xml", "/static/style.css"];

/// The form posts Furrowly's own pages make: `POST /read`, `POST /feedback` and the sign-in
/// `POST /login`. A browser form cannot carry a bearer, so these skip it and are held to
/// [`form_post_check`] instead, and all but `/login` to the page session too. Every other POST
/// (`/search`, `/extract`, the API) keeps the token.
pub const FORM_ROUTES: &[&str] = &["/read", "/feedback", "/login"];

pub fn is_page_route(method: &Method, path: &str) -> bool {
    method == Method::GET && PAGE_ROUTES.contains(&path)
}

pub fn is_form_route(method: &Method, path: &str) -> bool {
    method == Method::POST && FORM_ROUTES.contains(&path)
}

/// The page session cookie's name.
pub const SESSION_COOKIE: &str = "furrowly_session";

/// The page session cookie's value for `token`: a key derived from it, so a cookie that leaks
/// (every port on the host gets it) is not the API token, and rotating the token ends it.
pub fn session_value(token: &str) -> String {
    blake3::Hasher::new_derive_key("furrowly 2026-12 page session cookie v1")
        .update(token.as_bytes())
        .finalize()
        .to_hex()
        .to_string()
}

/// The `Set-Cookie` value that signs a browser in: host-only (no `Domain`), every path, hidden
/// from scripts, never sent with a cross-site request, kept 400 days (the browsers' cap).
pub fn session_cookie(token: &str) -> String {
    format!(
        "{SESSION_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000",
        session_value(token)
    )
}

/// True when any `furrowly_session` cookie is [`session_value`] of `token` (any of them, so one
/// set by a server on another local port cannot shadow the real one), or the bearer is
/// `token`. Only headers count, never the query. An empty token never matches.
pub fn page_session_ok(headers: &HeaderMap, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let want = session_value(token);
    let cookie = headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().strip_prefix(SESSION_COOKIE)?.strip_prefix('='))
        .any(|v| token_eq(v.as_bytes(), want.as_bytes()));
    cookie || bearer(headers).is_some_and(|b| token_eq(b, token.as_bytes()))
}

/// The guard's check for a form route, after the Host check: a single `Origin` equal to
/// `http://<Host>` (a missing or `null` one fails), `Sec-Fetch-Site` absent or `same-origin`,
/// `Content-Type` exactly `application/x-www-form-urlencoded`, a declared length of at most
/// [`SMALL_BODY_LIMIT`](crate::SMALL_BODY_LIMIT). The error is the status and fixed text to answer with.
pub fn form_post_check(
    headers: &HeaderMap,
    uri: &Uri,
    port: u16,
) -> Result<(), (StatusCode, &'static str)> {
    let mut sites = headers.get_all("sec-fetch-site").iter();
    let site_ok = match (sites.next(), sites.next()) {
        (None, _) => true,
        (Some(v), None) => v.as_bytes().eq_ignore_ascii_case(b"same-origin"),
        _ => false,
    };
    if !site_ok || !same_origin(headers, uri, port) {
        return Err((
            StatusCode::FORBIDDEN,
            "cross-origin form posts are not allowed",
        ));
    }
    let mut types = headers.get_all(CONTENT_TYPE).iter();
    let type_ok = matches!(
        (types.next(), types.next()),
        (Some(v), None) if v.as_bytes().eq_ignore_ascii_case(b"application/x-www-form-urlencoded")
    );
    if !type_ok {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "form posts must be application/x-www-form-urlencoded",
        ));
    }
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if declared.is_some_and(|n| n > crate::SMALL_BODY_LIMIT as u64) {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "request body too large"));
    }
    Ok(())
}

/// True when the request came from the user (typed URL, bookmark, this server's own pages):
/// `Sec-Fetch-Site` is absent, `none` or `same-origin`. Cross-site, same-site, unknown or
/// repeated values are false.
///
/// Old browsers send no `Sec-Fetch-Site` at all (Chrome before 76, Firefox before 90, Safari
/// before 16.4). Their requests count as user-initiated, so for them a link from another site
/// still runs a search instead of showing the confirmation; the confirmation protects only
/// browsers that send Fetch Metadata. Form posts are stricter and need the header's absence
/// to be backed by an `Origin` equal to this server.
pub fn user_initiated(headers: &HeaderMap) -> bool {
    let mut sites = headers.get_all("sec-fetch-site").iter();
    match (sites.next(), sites.next()) {
        (None, _) => true,
        (Some(v), None) => {
            v.as_bytes().eq_ignore_ascii_case(b"none")
                || v.as_bytes().eq_ignore_ascii_case(b"same-origin")
        }
        _ => false,
    }
}

/// True when the single `Origin` is exactly `http://<Host>` and `Host` is this server.
pub fn same_origin(headers: &HeaderMap, uri: &Uri, port: u16) -> bool {
    if !host_ok(headers, uri, port) {
        return false;
    }
    let mut origins = headers.get_all(ORIGIN).iter();
    let (Some(origin), None) = (origins.next(), origins.next()) else {
        return false;
    };
    let host = headers.get(HOST).and_then(|h| h.to_str().ok());
    host.is_some_and(|h| origin.as_bytes() == format!("http://{h}").as_bytes())
}

/// The credential from the single `Authorization: Bearer <token>` header, if any.
pub fn bearer(headers: &HeaderMap) -> Option<&[u8]> {
    let mut auths = headers.get_all(AUTHORIZATION).iter();
    let (Some(v), None) = (auths.next(), auths.next()) else {
        return None;
    };
    let v = v.as_bytes();
    let (scheme, rest) = v.split_at_checked(7)?;
    scheme
        .eq_ignore_ascii_case(b"bearer ")
        .then(|| rest.trim_ascii())
}

/// Constant-time token comparison over equal-length (zero-padded) buffers, plus a
/// constant-time length check. An empty expected token never matches.
pub fn token_eq(given: &[u8], expected: &[u8]) -> bool {
    if expected.is_empty() {
        return false;
    }
    let n = given.len().max(expected.len());
    let (mut a, mut b) = (given.to_vec(), expected.to_vec());
    a.resize(n, 0);
    b.resize(n, 0);
    let same_len = (given.len() as u64).ct_eq(&(expected.len() as u64));
    (a.ct_eq(&b) & same_len).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(*k, v.parse().unwrap());
        }
        m
    }

    #[test]
    fn host_rules() {
        let uri: Uri = "/x".parse().unwrap();
        assert!(host_ok(&h(&[("host", "127.0.0.1:9")]), &uri, 9));
        assert!(host_ok(&h(&[("host", "LOCALHOST:9")]), &uri, 9));
        for bad in [
            "127.0.0.1:8",
            "localhost.:9",
            "a@localhost:9",
            "[::1]:9",
            "localhost",
        ] {
            assert!(!host_ok(&h(&[("host", bad)]), &uri, 9), "{bad}");
        }
        assert!(!host_ok(&h(&[]), &uri, 9));
        let two = h(&[("host", "localhost:9"), ("host", "localhost:9")]);
        assert!(!host_ok(&two, &uri, 9));
        let abs: Uri = "http://evil.example/x".parse().unwrap();
        assert!(!host_ok(&h(&[("host", "localhost:9")]), &abs, 9));
    }

    #[test]
    fn origin_rules() {
        assert!(origin_ok(&h(&[]), 9));
        assert!(origin_ok(&h(&[("origin", "http://localhost:9")]), 9));
        assert!(!origin_ok(&h(&[("origin", "null")]), 9));
        assert!(!origin_ok(&h(&[("origin", "moz-extension://a.b")]), 9));
        assert!(!origin_ok(&h(&[("sec-fetch-site", "same-site")]), 9));
        let ext = h(&[
            ("origin", "moz-extension://ab-12"),
            ("sec-fetch-site", "cross-site"),
        ]);
        assert!(origin_ok(&ext, 9));
    }

    #[test]
    fn page_route_rules() {
        for p in [
            "/",
            "/search",
            "/read",
            "/suggest",
            "/opensearch.xml",
            "/static/style.css",
        ] {
            assert!(is_page_route(&Method::GET, p), "{p}");
            for m in [Method::HEAD, Method::POST, Method::OPTIONS, Method::PUT] {
                assert!(!is_page_route(&m, p), "{m} {p}");
            }
        }
        for p in [
            "/search/",
            "/extract",
            "/api/v1/tools",
            "/static/x.css",
            "//search",
            "",
        ] {
            assert!(!is_page_route(&Method::GET, p), "{p}");
        }
        assert!(page_origin_ok(&h(&[("sec-fetch-site", "cross-site")]), 9));
        assert!(page_origin_ok(&h(&[("origin", "http://127.0.0.1:9")]), 9));
        assert!(!page_origin_ok(
            &h(&[("origin", "chrome-extension://ab")]),
            9
        ));
        assert!(!page_origin_ok(
            &h(&[("origin", "https://evil.example")]),
            9
        ));
        assert!(!page_origin_ok(&h(&[("origin", "null")]), 9));
    }

    #[test]
    fn form_route_rules() {
        for p in ["/read", "/feedback", "/login"] {
            assert!(is_form_route(&Method::POST, p), "{p}");
            for m in [Method::GET, Method::HEAD, Method::PUT, Method::OPTIONS] {
                assert!(!is_form_route(&m, p), "{m} {p}");
            }
        }
        for p in [
            "/search",
            "/extract",
            "/read/",
            "/feedback/x",
            "/Read",
            "//read",
        ] {
            assert!(!is_form_route(&Method::POST, p), "{p}");
        }
    }

    #[test]
    fn form_post_rules() {
        let uri: Uri = "/read".parse().unwrap();
        let ok = [
            ("host", "127.0.0.1:9"),
            ("origin", "http://127.0.0.1:9"),
            ("content-type", "application/x-www-form-urlencoded"),
        ];
        assert_eq!(form_post_check(&h(&ok), &uri, 9), Ok(()));
        let mut same = ok.to_vec();
        same.push(("sec-fetch-site", "same-origin"));
        assert_eq!(form_post_check(&h(&same), &uri, 9), Ok(()));
        let status =
            |pairs: &[(&'static str, &str)]| form_post_check(&h(pairs), &uri, 9).map_err(|e| e.0);
        type Pairs<'a> = Vec<(&'static str, &'a str)>;
        fn without<'a>(base: &[(&'static str, &'a str)], k: &str) -> Pairs<'a> {
            base.iter()
                .filter(|(name, _)| *name != k)
                .copied()
                .collect()
        }
        fn with<'a>(base: &[(&'static str, &'a str)], k: &'static str, v: &'a str) -> Pairs<'a> {
            let mut m = without(base, k);
            m.push((k, v));
            m
        }
        let forbidden = Err(StatusCode::FORBIDDEN);
        assert_eq!(status(&without(&ok, "origin")), forbidden);
        assert_eq!(status(&with(&ok, "origin", "null")), forbidden);
        assert_eq!(
            status(&with(&ok, "origin", "https://evil.example")),
            forbidden
        );
        assert_eq!(
            status(&with(&ok, "origin", "http://localhost:9")),
            forbidden
        );
        assert_eq!(
            status(&with(&ok, "origin", "chrome-extension://abc")),
            forbidden
        );
        for site in ["cross-site", "same-site", "none", "weird"] {
            let mut m = ok.to_vec();
            m.push(("sec-fetch-site", site));
            assert_eq!(status(&m), forbidden, "{site}");
        }
        assert_eq!(
            status(&with(&ok, "content-type", "application/json")),
            Err(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert_eq!(
            status(&with(
                &ok,
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8"
            )),
            Err(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert_eq!(
            status(&without(&ok, "content-type")),
            Err(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert_eq!(status(&with(&ok, "content-length", "16384")), Ok(()));
        assert_eq!(
            status(&with(&ok, "content-length", "16385")),
            Err(StatusCode::PAYLOAD_TOO_LARGE)
        );
    }

    #[test]
    fn bearer_and_compare() {
        assert_eq!(
            bearer(&h(&[("authorization", "Bearer  t ")])),
            Some(&b"t"[..])
        );
        assert_eq!(bearer(&h(&[("authorization", "Token t")])), None);
        assert!(token_eq(b"abc", b"abc"));
        assert!(!token_eq(b"abc\0", b"abc"));
        assert!(!token_eq(b"ab", b"abc"));
        assert!(!token_eq(b"", b""));
    }
}
