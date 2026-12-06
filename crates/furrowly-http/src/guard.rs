//! Request guard (Global Constraints order): Host → Origin / Sec-Fetch-Site → token.
//! Pure checks here; the middleware wiring lives in `lib.rs`.

use axum::http::header::{AUTHORIZATION, HOST, ORIGIN};
use axum::http::{HeaderMap, Uri};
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

fn is_extension(origin: &str) -> bool {
    origin
        .strip_prefix("chrome-extension://")
        .or_else(|| origin.strip_prefix("moz-extension://"))
        .is_some_and(|id| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// An `Origin`, if present, must be this server or a browser extension (`null` refused);
/// `Sec-Fetch-Site: cross-site|same-site` is refused unless the origin is an extension.
pub fn origin_ok(headers: &HeaderMap, port: u16) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    let extension = match (origins.next(), origins.next()) {
        (None, _) => false,
        (Some(o), None) => match o.to_str() {
            Ok(o) if is_extension(o) => true,
            Ok(o) if o == format!("http://127.0.0.1:{port}") => false,
            Ok(o) if o == format!("http://localhost:{port}") => false,
            _ => return false,
        },
        _ => return false,
    };
    let cross = headers.get_all("sec-fetch-site").iter().any(|v| {
        v.as_bytes().eq_ignore_ascii_case(b"cross-site")
            || v.as_bytes().eq_ignore_ascii_case(b"same-site")
    });
    extension || !cross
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
