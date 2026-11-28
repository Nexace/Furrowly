//! URL crawl and privacy policy: what may be fetched, stored or exported.

use url::Url;

const CREDENTIAL_KEYS: &[&str] = &[
    "token",
    "access_token",
    "id_token",
    "refresh_token",
    "auth",
    "authorization",
    "api_key",
    "apikey",
    "key",
    "secret",
    "password",
    "passwd",
    "pwd",
    "session",
    "sessionid",
    "sid",
    "sig",
    "signature",
    "x-amz-signature",
    "x-amz-credential",
    "x-goog-signature",
    "x-goog-credential",
];

const SKIP_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg", "tif", "tiff", "avif", "heic", "mp3",
    "wav", "flac", "ogg", "m4a", "aac", "mp4", "mkv", "mov", "avi", "webm", "wmv", "flv", "zip",
    "tar", "gz", "tgz", "bz2", "xz", "7z", "rar", "exe", "msi", "dmg", "pkg", "deb", "rpm", "apk",
    "iso", "bin", "woff", "woff2", "ttf", "otf", "eot", "css", "js", "json", "wasm",
];

/// True when the URL carries userinfo or secret-looking parameters in the
/// query or the fragment (OAuth implicit-flow callbacks).
pub fn has_credentials(url: &Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return true;
    }
    // shortcut: fragment is only scanned as `k=v&k=v`, not as a `#/route?k=v` form.
    [url.query(), url.fragment()]
        .into_iter()
        .flatten()
        .any(pairs_have_credentials)
}

fn pairs_have_credentials(part: &str) -> bool {
    let (mut code, mut state) = (false, false);
    for (key, _) in url::form_urlencoded::parse(part.as_bytes()) {
        let key = key.to_ascii_lowercase();
        if CREDENTIAL_KEYS.contains(&key.as_str()) {
            return true;
        }
        code |= key == "code";
        state |= key == "state";
    }
    code && state
}

/// Lowercase, strip trailing dots, and punycode IDN names via the URL parser.
fn normalize_host(host: &str) -> String {
    let host = host.trim_end_matches('.');
    Url::parse(&format!("http://{host}/"))
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_owned()))
        .unwrap_or_else(|| host.to_ascii_lowercase())
}

/// True when `host` equals `domain` or is a subdomain of it.
pub fn host_in_domain(host: &str, domain: &str) -> bool {
    let (host, domain) = (normalize_host(host), normalize_host(domain));
    host == domain
        || host
            .strip_suffix(&domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// True for names that only resolve on a private network.
pub fn is_intranet_host(host: &str) -> bool {
    let host = normalize_host(host);
    !host.contains('.')
        || ["local", "internal", "lan", "home.arpa", "corp"]
            .iter()
            .any(|suffix| host_in_domain(&host, suffix))
}

/// True when the URL may be fetched and indexed.
pub fn is_crawlable(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") || has_credentials(url) {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if is_intranet_host(host) {
        return false;
    }
    let last = url.path().rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        Some((_, ext)) => !SKIP_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn flags_credentials() {
        for s in [
            "https://u:p@a.com/",
            "https://u@a.com/",
            "https://:p@a.com/",
            "https://a.com/?access_token=x",
            "https://a.com/?acc%65ss_token=x",
            "https://a.com/?Access_Token=x",
            "https://a.com/?q=1&q=2&token=x",
            "https://b.s3.amazonaws.com/f?X-Amz-Signature=1",
            "https://a.com/cb?code=1&state=2",
            "https://a.com/cb?State=2&CODE=1",
            "https://a.com/?API_KEY=z",
            "https://a.com/cb#access_token=abc&token_type=bearer",
            "https://a.com/cb#code=1&state=2",
        ] {
            assert!(has_credentials(&u(s)), "{s}");
        }
        for s in [
            "https://a.com/?code=rust",
            "https://a.com/?q=token",
            "https://a.com/#section",
            "https://a.com/?keyboard=1",
        ] {
            assert!(!has_credentials(&u(s)), "{s}");
        }
    }

    #[test]
    fn domain_matching() {
        assert!(host_in_domain("docs.rs", "docs.rs"));
        assert!(host_in_domain("A.Docs.RS.", "docs.rs"));
        assert!(host_in_domain("a.docs.rs", "docs.rs."));
        assert!(host_in_domain("BÜCHER.example", "bücher.example"));
        assert!(host_in_domain(
            "shop.bücher.example",
            "xn--bcher-kva.example"
        ));
        assert!(!host_in_domain("notdocs.rs", "docs.rs"));
        assert!(!host_in_domain("docs.rs.evil.com", "docs.rs"));
    }

    #[test]
    fn intranet_hosts() {
        for h in [
            "localhost",
            "LOCALHOST.",
            "printer",
            "nas.local",
            "NAS.Local.",
            "git.corp",
            "x.home.arpa",
            "a.internal",
            "b.lan",
        ] {
            assert!(is_intranet_host(h), "{h}");
        }
        for h in ["example.com", "local.example.com", "corp.example.com"] {
            assert!(!is_intranet_host(h), "{h}");
        }
    }

    #[test]
    fn crawlable() {
        for s in [
            "https://example.com/a.pdf",
            "http://example.com/",
            "https://example.com/a.PDF",
            "https://example.com/dir.png/page",
        ] {
            assert!(is_crawlable(&u(s)), "{s}");
        }
        for s in [
            "https://example.com/a.png",
            "https://example.com/a.PNG",
            "https://example.com/a.zip",
            "https://example.com/a.exe",
            "https://example.com/app.js",
            "https://example.com/d.json",
            "ftp://example.com/a",
            "https://u:p@example.com/",
            "https://example.com/?token=x",
            "http://localhost/",
            "http://printer/",
            "mailto:a@example.com",
        ] {
            assert!(!is_crawlable(&u(s)), "{s}");
        }
    }
}
