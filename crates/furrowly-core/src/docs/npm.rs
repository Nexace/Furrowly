//! npm registry version metadata, tarball integrity and package documentation
//! files.

use super::{DocDraft, DocsError};
use base64::Engine as _;
use sha2::{Digest, Sha512};
use url::Url;

/// A resolved npm version document.
#[derive(Debug)]
pub struct NpmVersion {
    pub version: semver::Version,
    pub tarball: Url,
    pub integrity: Option<String>,
    pub types: Option<String>,
}

/// URL of a version or dist-tag document: `{base}{name}/{version_or_tag}`,
/// with a scope's `/` percent-encoded as `%2f`. The tag is validated so it
/// cannot add path segments or climb out of the package path.
pub fn npm_version_url(base: &Url, name: &str, version_or_tag: &str) -> Result<Url, DocsError> {
    if version_or_tag.is_empty() || version_or_tag.contains('/') || version_or_tag.contains("..") {
        return Err(DocsError::InvalidSpec(format!(
            "invalid version or tag: {version_or_tag:?}"
        )));
    }
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|_| DocsError::InvalidSpec(format!("not a base URL: {base}")))?
        .pop_if_empty()
        .push(name)
        .push(version_or_tag);
    // The segment encoder uppercases escapes; keep the registry's `%2f`.
    let path = url.path().replace("%2F", "%2f");
    url.set_path(&path);
    Ok(url)
}

/// The registry fields Furrowly reads; unknown fields are ignored.
#[derive(serde::Deserialize)]
struct VersionDoc {
    version: String,
    dist: Dist,
    #[serde(default, deserialize_with = "optional_string")]
    types: Option<String>,
    #[serde(default, deserialize_with = "optional_string")]
    typings: Option<String>,
}

/// A `types`-style field: a non-string value, or an empty string, is `None`.
fn optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: Option<serde_json::Value> = serde::Deserialize::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    })
}

#[derive(serde::Deserialize)]
struct Dist {
    tarball: String,
    integrity: Option<String>,
}

/// Parse the trimmed registry response for one version.
#[allow(dead_code)] // Used by npm unit tests.
pub fn parse_version_doc(json: &[u8]) -> Result<NpmVersion, DocsError> {
    parse_version_doc_with(json, false)
}

/// Like [`parse_version_doc`]; `allow_http` also accepts an `http` tarball URL (tests that
/// serve a registry from a local server).
pub fn parse_version_doc_with(json: &[u8], allow_http: bool) -> Result<NpmVersion, DocsError> {
    let doc: VersionDoc =
        serde_json::from_slice(json).map_err(|e| DocsError::Parse(e.to_string()))?;
    let version = semver::Version::parse(&doc.version)
        .map_err(|e| DocsError::Parse(format!("{}: {e}", doc.version)))?;
    let tarball =
        Url::parse(&doc.dist.tarball).map_err(|e| DocsError::Parse(format!("tarball URL: {e}")))?;
    if tarball.scheme() != "https" && !(allow_http && tarball.scheme() == "http") {
        return Err(DocsError::Parse(format!(
            "tarball URL is not https: {tarball}"
        )));
    }
    Ok(NpmVersion {
        version,
        tarball,
        integrity: doc.dist.integrity,
        types: doc.types.or(doc.typings),
    })
}

/// Check tarball bytes against the `sha512-` entries of an SRI string. SRI is a
/// whitespace-separated list of `algorithm-base64` tokens; every `sha512-`
/// token must match, so a single bad token fails closed.
pub fn verify_integrity(bytes: &[u8], sri: Option<&str>) -> Result<(), DocsError> {
    let mut found = false;
    for token in sri
        .into_iter()
        .flat_map(str::split_whitespace)
        .filter_map(|token| token.strip_prefix("sha512-"))
    {
        found = true;
        let expected = base64::engine::general_purpose::STANDARD
            .decode(token)
            .map_err(|e| DocsError::Integrity(format!("invalid sha512 integrity: {e}")))?;
        if Sha512::digest(bytes).as_slice() != expected.as_slice() {
            return Err(DocsError::Integrity("sha512 integrity mismatch".to_owned()));
        }
    }
    if found {
        Ok(())
    } else {
        Err(DocsError::Integrity("missing sha512 integrity".to_owned()))
    }
}

/// Path relative to the tarball root; the first component is always dropped.
fn relative(path: &str) -> Option<&str> {
    path.split_once('/').map(|(_, rel)| rel)
}

fn is_readme(rel: &str) -> bool {
    !rel.contains('/')
        && matches!(
            rel.to_ascii_lowercase().as_str(),
            "readme" | "readme.md" | "readme.markdown" | "readme.txt"
        )
}

/// Whether a tarball path holds a documentation file worth storing. Nested
/// `node_modules` and `..` segments are never docs. With no `types` field only
/// the root `index.d.ts` counts as a declaration file. The `docs/` match is
/// case-sensitive, so `DOCS/a.md` is not selected.
pub fn is_npm_doc_file(path: &str, types: Option<&str>) -> bool {
    let Some(rel) = relative(path) else {
        return false;
    };
    if rel
        .split('/')
        .any(|part| part == "node_modules" || part == "..")
    {
        return false;
    }
    if is_readme(rel) {
        return true;
    }
    let lower = rel.to_ascii_lowercase();
    if lower.ends_with(".d.ts") {
        return match types {
            Some(types) => types.trim_start_matches("./") == rel,
            None => rel == "index.d.ts",
        };
    }
    lower.ends_with(".md") && (rel.starts_with("docs/") || rel.starts_with("doc/"))
}

/// Longest run of backticks in `text`.
fn longest_backticks(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// Turn already-filtered tarball files into drafts: the root README links to
/// npmjs, everything else to unpkg. The caller pre-filters with
/// [`is_npm_doc_file`] and the package's real `types` field; here only empty
/// files and `..` segments are skipped. Files are sorted by path and the first
/// draft for a URL wins, so README variants never collide.
pub fn npm_documents(
    mut files: Vec<(String, Vec<u8>)>,
    name: &str,
    version: &semver::Version,
) -> Vec<DocDraft> {
    let prefix = format!("{name}@{version}");
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut drafts = Vec::new();
    for (path, bytes) in files {
        if bytes.is_empty() {
            continue;
        }
        let Some(rel) = relative(&path) else {
            continue;
        };
        if rel.split('/').any(|part| part == "..") {
            continue;
        }
        let content = String::from_utf8_lossy(&bytes);
        let url = if is_readme(rel) {
            let Ok(url) = Url::parse(&format!("https://www.npmjs.com/package/{name}/v/{version}"))
            else {
                continue;
            };
            url
        } else {
            let mut url = Url::parse("https://unpkg.com/").expect("static URL");
            {
                let mut segments = url.path_segments_mut().expect("base URL");
                segments.push(&prefix);
                segments.extend(rel.split('/'));
            }
            url
        };
        if drafts.iter().any(|d: &DocDraft| d.url == url) {
            continue;
        }
        let markdown = if rel.to_ascii_lowercase().ends_with(".d.ts") {
            let fence = "`".repeat(longest_backticks(&content).max(2) + 1);
            format!("{fence}ts\n{}\n{fence}\n", content.trim_end())
        } else {
            content.into_owned()
        };
        drafts.push(DocDraft {
            url,
            title: format!("{prefix} {rel}"),
            markdown,
        });
    }
    drafts
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/npm/left-pad-1.3.0.json");
    const TARBALL: &str = "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz";

    fn reg() -> Url {
        Url::parse("https://registry.npmjs.org/").unwrap()
    }

    fn v130() -> semver::Version {
        semver::Version::new(1, 3, 0)
    }

    fn draft<'a>(docs: &'a [DocDraft], suffix: &str) -> &'a DocDraft {
        docs.iter()
            .find(|d| d.title.ends_with(suffix))
            .unwrap_or_else(|| panic!("no draft titled …{suffix}"))
    }

    #[test]
    fn scoped_name_is_percent_encoded() {
        assert_eq!(
            npm_version_url(&reg(), "@types/node", "22.1.0")
                .unwrap()
                .as_str(),
            "https://registry.npmjs.org/@types%2fnode/22.1.0"
        );
    }

    #[test]
    fn latest_tag_url() {
        assert_eq!(
            npm_version_url(&reg(), "left-pad", "latest")
                .unwrap()
                .as_str(),
            "https://registry.npmjs.org/left-pad/latest"
        );
    }

    #[test]
    fn rejects_unsafe_version_or_tag() {
        for bad in ["", "../x", "a/b"] {
            let err = npm_version_url(&reg(), "left-pad", bad).unwrap_err();
            assert!(matches!(err, DocsError::InvalidSpec(_)), "{err:?}");
        }
    }

    #[test]
    fn parses_version_doc_fixture() {
        let v = parse_version_doc(FIXTURE.as_bytes()).unwrap();
        assert_eq!(v.version, v130());
        assert_eq!(v.tarball.as_str(), TARBALL);
        assert_eq!(
            v.integrity.as_deref(),
            Some(concat!(
                "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/",
                "aVx2HrNcqQGsdot8ghrjyrvMCoEA=="
            ))
        );
        assert_eq!(v.types.as_deref(), Some("index.d.ts"));
    }

    #[test]
    fn typings_field_fallback() {
        let json = FIXTURE.replace("\"types\":", "\"typings\":");
        assert!(!json.contains("\"types\""));
        let v = parse_version_doc(json.as_bytes()).unwrap();
        assert_eq!(v.types.as_deref(), Some("index.d.ts"));

        let bare = br#"{"version":"1.0.0","dist":{"tarball":"https://x.test/a.tgz"}}"#;
        let v = parse_version_doc(bare).unwrap();
        assert_eq!(v.types, None);
        assert_eq!(v.integrity, None);
    }

    #[test]
    fn non_string_or_empty_types_are_none() {
        for field in ["types", "typings"] {
            for value in ["\"\"", "5", "null", "{}"] {
                let json = format!(
                    r#"{{"version":"1.0.0","dist":{{"tarball":"https://x.test/a.tgz"}},"{field}":{value}}}"#
                );
                let v = parse_version_doc(json.as_bytes()).unwrap();
                assert_eq!(v.types, None, "{field}: {value}");
            }
        }
    }

    #[test]
    fn rejects_non_https_tarball() {
        let json = FIXTURE.replace(TARBALL, "http://registry.npmjs.org/left-pad/-/x.tgz");
        let err = parse_version_doc(json.as_bytes()).unwrap_err();
        assert!(matches!(err, DocsError::Parse(_)), "{err:?}");
        // Only a local test registry may opt in to http; any other scheme stays refused.
        assert!(parse_version_doc_with(json.as_bytes(), true).is_ok());
        let ftp = FIXTURE.replace(TARBALL, "ftp://registry.npmjs.org/left-pad/-/x.tgz");
        assert!(parse_version_doc_with(ftp.as_bytes(), true).is_err());

        for bad in [
            &b"not json"[..],
            &br#"{"version":"1.0.0","dist":{}}"#[..],
            &br#"{"version":"not-semver","dist":{"tarball":"https://x.test/a.tgz"}}"#[..],
        ] {
            let err = parse_version_doc(bad).unwrap_err();
            assert!(matches!(err, DocsError::Parse(_)), "{err:?}");
        }
    }

    #[test]
    fn integrity_ok_and_mismatch() {
        let bytes = b"left pad tarball bytes";
        let sri = format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
        );
        assert!(verify_integrity(bytes, Some(&sri)).is_ok());

        let mut flipped = bytes.to_vec();
        flipped[0] ^= 1;
        let err = verify_integrity(&flipped, Some(&sri)).unwrap_err();
        assert!(matches!(err, DocsError::Integrity(_)), "{err:?}");
    }

    #[test]
    fn integrity_picks_sha512_among_several() {
        let bytes = b"left pad tarball bytes";
        let sha512 = format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
        );
        let sha1 = format!(
            "sha1-{}",
            base64::engine::general_purpose::STANDARD.encode([0u8; 20])
        );
        assert!(verify_integrity(bytes, Some(&format!("{sha1} {sha512}"))).is_ok());
        assert!(verify_integrity(bytes, Some(&format!("{sha512} {sha1}"))).is_ok());
    }

    #[test]
    fn integrity_requires_every_sha512_token_to_match() {
        let bytes = b"left pad tarball bytes";
        let good = format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
        );
        let bogus = format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode([0u8; 64])
        );
        let err = verify_integrity(bytes, Some(&format!("{good} {bogus}"))).unwrap_err();
        assert!(matches!(err, DocsError::Integrity(_)), "{err:?}");
    }

    #[test]
    fn integrity_without_sha512_rejected() {
        let sha1 = format!(
            "sha1-{}",
            base64::engine::general_purpose::STANDARD.encode([0u8; 20])
        );
        for sri in [None, Some(sha1.as_str()), Some("sha512-not base64")] {
            let err = verify_integrity(b"bytes", sri).unwrap_err();
            assert!(matches!(err, DocsError::Integrity(_)), "{err:?}");
        }
    }

    #[test]
    fn selects_doc_files() {
        for (p, types, want) in [
            ("package/README.md", None, true),
            ("package/readme.markdown", None, true),
            ("package/docs/guide/intro.md", None, true),
            ("package/doc/a.md", None, true),
            ("package/index.d.ts", None, true),
            ("package/lib/a.d.ts", None, false),
            ("package/dist/index.d.ts", Some("./dist/index.d.ts"), true),
            ("package/index.d.ts", Some("./dist/index.d.ts"), false),
            ("package/src/a.js", None, false),
            ("package/docs/../x.md", None, false),
            ("package/DOCS/a.md", None, false),
            ("package/node_modules/x/README.md", None, false),
            ("node/README.md", None, true),
        ] {
            assert_eq!(is_npm_doc_file(p, types), want, "{p}");
        }
    }

    #[test]
    fn readme_url_and_title() {
        let files = vec![(
            "package/README.md".to_owned(),
            b"# Left Pad\n\nPads left.".to_vec(),
        )];
        let docs = npm_documents(files, "left-pad", &v130());
        assert_eq!(docs.len(), 1);
        assert_eq!(
            docs[0].url.as_str(),
            "https://www.npmjs.com/package/left-pad/v/1.3.0"
        );
        assert_eq!(docs[0].title, "left-pad@1.3.0 README.md");
        assert!(docs[0].markdown.contains("Pads left."));
    }

    #[test]
    fn other_files_use_unpkg_url_and_dts_is_fenced() {
        let files = vec![(
            "package/dist/index.d.ts".to_owned(),
            b"export declare function leftPad(s: string): string;".to_vec(),
        )];
        let docs = npm_documents(files, "left-pad", &v130());
        assert_eq!(docs.len(), 1);
        assert_eq!(
            docs[0].url.as_str(),
            "https://unpkg.com/left-pad@1.3.0/dist/index.d.ts"
        );
        assert_eq!(docs[0].title, "left-pad@1.3.0 dist/index.d.ts");
        assert!(docs[0].markdown.contains("```ts"));
        assert!(docs[0].markdown.contains("export declare function leftPad"));
    }

    #[test]
    fn empty_and_non_utf8_files() {
        let files = vec![
            ("package/README.md".to_owned(), b"# Left Pad".to_vec()),
            ("package/docs/empty.md".to_owned(), Vec::new()),
            ("package/docs/bin.md".to_owned(), vec![0xff, 0xfe, b'a']),
        ];
        let docs = npm_documents(files, "left-pad", &v130());
        assert_eq!(docs.len(), 2);
        let bin = draft(&docs, "docs/bin.md");
        assert!(bin.markdown.contains('\u{fffd}'));
        assert!(bin.markdown.contains('a'));
    }

    #[test]
    fn skips_dotdot_segments() {
        let files = vec![("package/docs/../x.md".to_owned(), b"x".to_vec())];
        assert!(npm_documents(files, "left-pad", &v130()).is_empty());
    }

    #[test]
    fn hash_and_query_in_paths_get_distinct_urls() {
        let files = vec![
            ("package/docs/a#1.md".to_owned(), b"one".to_vec()),
            ("package/docs/a#2.md".to_owned(), b"two".to_vec()),
            ("package/docs/a?1.md".to_owned(), b"three".to_vec()),
        ];
        let docs = npm_documents(files, "left-pad", &v130());
        assert_eq!(docs.len(), 3);
        assert_eq!(
            docs[0].url.as_str(),
            "https://unpkg.com/left-pad@1.3.0/docs/a%231.md"
        );
        assert_eq!(
            docs[1].url.as_str(),
            "https://unpkg.com/left-pad@1.3.0/docs/a%232.md"
        );
        assert_eq!(
            docs[2].url.as_str(),
            "https://unpkg.com/left-pad@1.3.0/docs/a%3F1.md"
        );
    }

    #[test]
    fn readme_variants_collapse_to_one_draft() {
        let files = vec![
            ("package/readme.txt".to_owned(), b"txt".to_vec()),
            ("package/README.md".to_owned(), b"md".to_vec()),
        ];
        let docs = npm_documents(files, "left-pad", &v130());
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "left-pad@1.3.0 README.md");
        assert_eq!(
            docs[0].url.as_str(),
            "https://www.npmjs.com/package/left-pad/v/1.3.0"
        );
    }

    #[test]
    fn dts_fence_outgrows_backtick_runs() {
        let files = vec![(
            "package/index.d.ts".to_owned(),
            b"const a = `x`;\nconst b = ````;".to_vec(),
        )];
        let docs = npm_documents(files, "left-pad", &v130());
        assert_eq!(docs.len(), 1);
        assert!(
            docs[0].markdown.starts_with("`````ts\n"),
            "{}",
            docs[0].markdown
        );
        assert!(docs[0].markdown.ends_with("\n`````\n"));
    }
}
