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

/// Normalize a domain or URL for a domain-wide exclusion.
pub fn normalize_domain(input: &str) -> Option<String> {
    let input = input.trim();
    let parsed = Url::parse(&if input.contains("://") {
        input.to_owned()
    } else {
        format!("http://{input}")
    })
    .ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.trim_end_matches('.');
    // `*.example.com` and `.example.com` mean "the domain and its subdomains", which is what an
    // exclusion always covers; strip the marker instead of storing a name that matches nothing.
    let host = host
        .strip_prefix("*.")
        .or_else(|| host.strip_prefix('.'))
        .unwrap_or(host);
    let valid =
        !host.is_empty() && !host.contains('*') && host.split('.').all(|label| !label.is_empty());
    valid.then(|| normalize_host(host))
}

/// True when `host` equals `domain` or is a subdomain of it.
pub fn host_in_domain(host: &str, domain: &str) -> bool {
    let (host, domain) = (normalize_host(host), normalize_host(domain));
    host == domain
        || host
            .strip_suffix(&domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// True for names that only resolve on a private network (`*.localhost` is loopback by RFC 6761).
pub fn is_intranet_host(host: &str) -> bool {
    let host = normalize_host(host);
    // IP literals are handled by the private/reserved address checks, not as intranet names.
    if host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok()
    {
        return false;
    }
    !host.contains('.')
        || ["local", "internal", "lan", "home.arpa", "corp", "localhost"]
            .iter()
            .any(|suffix| host_in_domain(&host, suffix))
}

/// True when `host` is an IP literal in a private, loopback, link-local or otherwise reserved
/// range (v4 or v6, with or without brackets). The fetcher refuses these at connect time; this
/// lets imports count them as skipped instead of queueing them.
pub fn is_private_ip_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<std::net::IpAddr>()
        .is_ok_and(crate::fetch::is_blocked_ip)
}

/// Input with userinfo, query and fragment removed, safe to put in an error message.
pub(crate) fn redact_input(input: &str) -> String {
    let head = &input[..input.find(['?', '#']).unwrap_or(input.len())];
    let head = head.rfind('@').map_or(head, |at| &head[at + 1..]);
    head.chars().take(100).collect()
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

    #[test]
    fn normalize_excluded_domains() {
        assert_eq!(
            normalize_domain("Example.COM.").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            normalize_domain("https://sub.Example.com/path?q=1").as_deref(),
            Some("sub.example.com")
        );
        assert_eq!(
            normalize_domain("bücher.example").as_deref(),
            Some("xn--bcher-kva.example")
        );
        for input in ["", " ", "http://", "user@example.com"] {
            assert_eq!(normalize_domain(input), None);
        }
        assert_eq!(
            normalize_domain("*.Bank.example").as_deref(),
            Some("bank.example")
        );
        assert_eq!(
            normalize_domain(".bank.example").as_deref(),
            Some("bank.example")
        );
        for input in ["*", "*.", "a.*.b.example", "x*.example", "a..example", ".."] {
            assert_eq!(normalize_domain(input), None, "{input:?}");
        }
    }

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn private_ip_literals_are_detected() {
        for host in [
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "127.0.0.1",
            "169.254.1.1",
            "[::1]",
            "::1",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "[fe80::1]",
        ] {
            assert!(is_private_ip_host(host), "{host}");
        }
        for host in [
            "8.8.8.8",
            "172.32.0.1",
            "example.org",
            "2606:4700::1",
            "[2606:4700::1]",
        ] {
            assert!(!is_private_ip_host(host), "{host}");
        }
    }

    #[test]
    fn redact_input_drops_userinfo_query_and_fragment() {
        assert_eq!(
            redact_input("http://u:pw@example.org/a?token=x#frag"),
            "example.org/a"
        );
        assert_eq!(redact_input("ftp://a.b?secret=1"), "ftp://a.b");
        assert_eq!(redact_input("plain.example"), "plain.example");
        assert!(!redact_input("x:p@w@h/?k=v").contains('p'));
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
            "app.localhost",
            "A.B.LOCALHOST.",
        ] {
            assert!(is_intranet_host(h), "{h}");
        }
        for h in [
            "example.com",
            "local.example.com",
            "corp.example.com",
            "localhost.example.com",
            "notlocalhost.com",
        ] {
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
            "https://[2606:4700:4700::1111]/",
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
            "http://app.localhost/",
            "mailto:a@example.com",
        ] {
            assert!(!is_crawlable(&u(s)), "{s}");
        }
    }
}
