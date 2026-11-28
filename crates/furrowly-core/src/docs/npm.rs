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
/// with a scope's `/` percent-encoded as `%2f`.
pub fn npm_version_url(base: &Url, name: &str, version_or_tag: &str) -> Url {
    let url = format!(
        "{}/{}/{}",
        base.as_str().trim_end_matches('/'),
        name.replace('/', "%2f"),
        version_or_tag
    );
    Url::parse(&url).unwrap_or_else(|_| base.clone())
}

/// The registry fields Furrowly reads; unknown fields are ignored.
#[derive(serde::Deserialize)]
struct VersionDoc {
    version: String,
    dist: Dist,
    types: Option<String>,
    typings: Option<String>,
}

#[derive(serde::Deserialize)]
struct Dist {
    tarball: String,
    integrity: Option<String>,
}

/// Parse the trimmed registry response for one version.
pub fn parse_version_doc(json: &[u8]) -> Result<NpmVersion, DocsError> {
    let doc: VersionDoc =
        serde_json::from_slice(json).map_err(|e| DocsError::Parse(e.to_string()))?;
    let version = semver::Version::parse(&doc.version)
        .map_err(|e| DocsError::Parse(format!("{}: {e}", doc.version)))?;
    let tarball =
        Url::parse(&doc.dist.tarball).map_err(|e| DocsError::Parse(format!("tarball URL: {e}")))?;
    if tarball.scheme() != "https" {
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

/// Check tarball bytes against the `sha512-` entry of an SRI string. SRI is a
/// whitespace-separated list of `algorithm-base64` tokens.
pub fn verify_integrity(bytes: &[u8], sri: Option<&str>) -> Result<(), DocsError> {
    let missing = || DocsError::Integrity("missing sha512 integrity".to_owned());
    let expected = sri
        .and_then(|sri| {
            sri.split_whitespace()
                .find_map(|token| token.strip_prefix("sha512-"))
        })
        .ok_or_else(missing)?;
    let expected = base64::engine::general_purpose::STANDARD
        .decode(expected)
        .map_err(|e| DocsError::Integrity(format!("invalid sha512 integrity: {e}")))?;
    if Sha512::digest(bytes).as_slice() != expected.as_slice() {
        return Err(DocsError::Integrity("sha512 integrity mismatch".to_owned()));
    }
    Ok(())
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

/// Whether a tarball path holds a documentation file worth storing.
pub fn is_npm_doc_file(path: &str, types: Option<&str>) -> bool {
    let Some(rel) = relative(path) else {
        return false;
    };
    if rel.split('/').any(|part| part == "node_modules") {
        return false;
    }
    if is_readme(rel) {
        return true;
    }
    let lower = rel.to_ascii_lowercase();
    if lower.ends_with(".d.ts") {
        return match types {
            Some(types) => types.trim_start_matches("./") == rel,
            None => true,
        };
    }
    lower.ends_with(".md") && (rel.starts_with("docs/") || rel.starts_with("doc/"))
}

/// Turn tarball files into drafts: the root README links to npmjs, everything
/// else to unpkg.
pub fn npm_documents(
    files: Vec<(String, Vec<u8>)>,
    name: &str,
    version: &semver::Version,
) -> Vec<DocDraft> {
    let prefix = format!("{name}@{version}");
    let mut drafts = Vec::new();
    for (path, bytes) in files {
        if bytes.is_empty() || !is_npm_doc_file(&path, None) {
            continue;
        }
        let Some(rel) = relative(&path) else {
            continue;
        };
        let content = String::from_utf8_lossy(&bytes);
        let url = if is_readme(rel) {
            format!("https://www.npmjs.com/package/{name}/v/{version}")
        } else {
            format!("https://unpkg.com/{prefix}/{rel}")
        };
        let Ok(url) = Url::parse(&url) else {
            continue;
        };
        let markdown = if rel.to_ascii_lowercase().ends_with(".d.ts") {
            format!("```ts\n{}\n```\n", content.trim_end())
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
            npm_version_url(&reg(), "@types/node", "22.1.0").as_str(),
            "https://registry.npmjs.org/@types%2fnode/22.1.0"
        );
    }

    #[test]
    fn latest_tag_url() {
        assert_eq!(
            npm_version_url(&reg(), "left-pad", "latest").as_str(),
            "https://registry.npmjs.org/left-pad/latest"
        );
    }

    #[test]
    fn parses_version_doc_fixture() {
        let v = parse_version_doc(FIXTURE.as_bytes()).unwrap();
        assert_eq!(v.version, v130());
        assert_eq!(v.tarball.as_str(), TARBALL);
        assert_eq!(
            v.integrity.as_deref(),
            Some(concat!(
                "sha512-CYE6cjDGDqYgbONpI88LE1F6jhkI9uqoC16TN0HxV2zxpkgQpLo/",
                "rPdfcoH11eVqgpiWF0IOsrd9mOltqPdvrg=="
            ))
        );
        assert_eq!(v.types.as_deref(), Some("./index.d.ts"));
    }

    #[test]
    fn typings_field_fallback() {
        let json = FIXTURE.replace("\"types\":", "\"typings\":");
        assert!(!json.contains("\"types\""));
        let v = parse_version_doc(json.as_bytes()).unwrap();
        assert_eq!(v.types.as_deref(), Some("./index.d.ts"));

        let bare = br#"{"version":"1.0.0","dist":{"tarball":"https://x.test/a.tgz"}}"#;
        let v = parse_version_doc(bare).unwrap();
        assert_eq!(v.types, None);
        assert_eq!(v.integrity, None);
    }

    #[test]
    fn rejects_non_https_tarball() {
        let json = FIXTURE.replace(TARBALL, "http://registry.npmjs.org/left-pad/-/x.tgz");
        let err = parse_version_doc(json.as_bytes()).unwrap_err();
        assert!(matches!(err, DocsError::Parse(_)), "{err:?}");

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
            ("package/dist/index.d.ts", Some("./dist/index.d.ts"), true),
            ("package/index.d.ts", Some("./dist/index.d.ts"), false),
            ("package/src/a.js", None, false),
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
            (
                "package/node_modules/x/README.md".to_owned(),
                b"nested".to_vec(),
            ),
        ];
        let docs = npm_documents(files, "left-pad", &v130());
        assert_eq!(docs.len(), 2);
        let bin = draft(&docs, "docs/bin.md");
        assert!(bin.markdown.contains('\u{fffd}'));
        assert!(bin.markdown.contains('a'));
        assert!(docs.iter().all(|d| !d.markdown.contains("nested")));
    }
}
