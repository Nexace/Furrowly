//! URL canonicalization and content hashing.

pub use url::Url;

/// Reasons a URL cannot be canonicalized.
#[derive(Debug, thiserror::Error)]
pub enum UrlError {
    #[error("invalid URL: {0}")]
    Parse(#[from] url::ParseError),
    #[error("unsupported URL scheme: {0}")]
    Scheme(String),
}

/// Canonical URL: lowercase scheme/host, no default port, no fragment, no
/// tracking parameters, query sorted. Path case and trailing slashes kept.
pub fn canonicalize(input: &str) -> Result<Url, UrlError> {
    let mut url = Url::parse(input)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(UrlError::Scheme(url.scheme().to_owned()));
    }
    url.set_fragment(None);

    // shortcut: tracking keys are matched on the raw query key, not decoded.
    let query = url.query().map(|query| {
        let mut pairs: Vec<&str> = query
            .split('&')
            .filter(|pair| !pair.is_empty() && !is_tracker(query_key(pair)))
            .collect();
        pairs.sort_by(|a, b| query_key(a).cmp(query_key(b)));
        pairs.join("&")
    });
    url.set_query(query.as_deref().filter(|query| !query.is_empty()));
    Ok(url)
}

fn query_key(pair: &str) -> &str {
    pair.split_once('=').map_or(pair, |(key, _)| key)
}

fn is_tracker(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("utm_")
        || matches!(
            key.as_str(),
            "gclid" | "fbclid" | "msclkid" | "mc_eid" | "ref_src" | "_ga"
        )
}

/// Per-host counting key: the host, plus `:port` when the port is not the scheme default.
pub fn host_key(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

/// BLAKE3 hash of `text` as lowercase hex.
pub fn content_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tracking_and_fragment_and_sorts_query() {
        let u =
            canonicalize("HTTPS://Example.COM:443/a?utm_source=x&b=2&fbclid=y&a=1#top").unwrap();
        assert_eq!(u.as_str(), "https://example.com/a?a=1&b=2");
    }

    #[test]
    fn removes_known_trackers() {
        let u = canonicalize(
            "https://example.com/p?utm_source=x&utm_medium=y&gclid=1&fbclid=2&msclkid=3&mc_eid=4&ref_src=5&_ga=6&keep=ok",
        )
        .unwrap();
        assert_eq!(u.as_str(), "https://example.com/p?keep=ok");
    }

    #[test]
    fn empty_query_drops_question_mark() {
        assert_eq!(
            canonicalize("http://a.com/?utm_x=1").unwrap().as_str(),
            "http://a.com/"
        );
    }

    #[test]
    fn rejects_non_http_schemes() {
        assert!(canonicalize("file:///etc/passwd").is_err());
        assert!(canonicalize("javascript:alert(1)").is_err());
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(content_hash("abc"), content_hash("abc"));
        assert_ne!(content_hash("abc"), content_hash("abd"));
    }
}
