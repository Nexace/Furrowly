//! Rustdoc JSON documents: one draft per public item, with item summaries and
//! inherent/trait item docs appended.

use std::collections::HashMap;
use std::fmt;
use std::io::Read;

use super::{DocDraft, DocsError};
use url::Url;

/// Oldest rustdoc JSON `format_version` Furrowly understands; older documents
/// are rejected so the caller can fall back to crawling docs.rs.
pub const MIN_RUSTDOC_FORMAT: u32 = 61;

/// Per-item markdown cap; longer item docs are truncated at a char boundary.
pub const MAX_ITEM_MARKDOWN: usize = 256 * 1024;

/// A parsed rustdoc JSON document.
#[derive(Debug)]
pub struct RustdocDocs {
    pub format_version: u32,
    pub drafts: Vec<DocDraft>,
}

/// URL of a crate's rustdoc JSON on docs.rs: `{base}crate/{name}/{version}/json`.
pub fn rustdoc_json_url(base: &Url, name: &str, version: &semver::Version) -> Url {
    let mut url = base.clone();
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.pop_if_empty();
        segments.push("crate");
        segments.push(name);
        segments.push(&version.to_string());
        segments.push("json");
    }
    url
}

/// Parse rustdoc JSON into one document per public item of the crate itself.
pub fn rustdoc_documents<R: Read>(
    json: R,
    docs_rs: &Url,
    name: &str,
    version: &semver::Version,
) -> Result<RustdocDocs, DocsError> {
    let root: Root = serde_json::from_reader(json).map_err(|e| DocsError::Parse(e.to_string()))?;
    if root.format_version < MIN_RUSTDOC_FORMAT {
        return Err(DocsError::Parse(format!(
            "rustdoc JSON format {} is older than supported",
            root.format_version
        )));
    }

    let mut base = docs_rs.clone();
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }

    let mut drafts = Vec::new();
    for (id, summary) in &root.paths {
        if summary.crate_id != 0 {
            continue;
        }
        let Some((item_name, parents)) = summary.path.split_last() else {
            continue;
        };
        let Some((label, prefix)) = kind_label_prefix(&summary.kind) else {
            continue;
        };
        let Some(item) = root.index.get(id) else {
            continue;
        };
        let dir = if parents.is_empty() {
            String::new()
        } else {
            format!("{}/", parents.join("/"))
        };
        let file = if summary.kind == "module" {
            format!("{dir}{item_name}/index.html")
        } else {
            format!("{dir}{prefix}.{item_name}.html")
        };
        let url = base
            .join(&format!("{name}/{version}/{file}"))
            .map_err(|e| DocsError::Parse(e.to_string()))?;
        let title = summary.path.join("::");
        drafts.push(DocDraft {
            url,
            markdown: item_markdown(&root.index, item, label, &title),
            title,
        });
    }
    drafts.sort_by(|a, b| a.url.as_str().cmp(b.url.as_str()));
    Ok(RustdocDocs {
        format_version: root.format_version,
        drafts,
    })
}

/// The parsed pieces of rustdoc JSON Furrowly needs. Unknown fields are
/// ignored, so newer format versions with extra data still load.
#[derive(serde::Deserialize)]
struct Root {
    format_version: u32,
    index: HashMap<String, Item>,
    paths: HashMap<String, Summary>,
}

#[derive(serde::Deserialize)]
struct Item {
    name: Option<String>,
    docs: Option<String>,
    inner: Inner,
}

#[derive(serde::Deserialize)]
struct Summary {
    crate_id: u32,
    path: Vec<String>,
    kind: String,
}

#[derive(serde::Deserialize)]
struct Inner {
    #[serde(rename = "struct")]
    struct_: Option<Container>,
    #[serde(rename = "enum")]
    enum_: Option<Container>,
    #[serde(rename = "union")]
    union_: Option<Container>,
    #[serde(rename = "trait")]
    trait_: Option<Container>,
    #[serde(rename = "impl")]
    impl_: Option<Impl>,
}

#[derive(serde::Deserialize)]
struct Container {
    #[serde(default)]
    impls: Vec<Id>,
    #[serde(default)]
    items: Vec<Id>,
}

#[derive(serde::Deserialize)]
struct Impl {
    #[serde(default)]
    items: Vec<Id>,
    /// `null` for inherent impls; only presence matters.
    #[serde(rename = "trait", default)]
    trait_: Option<serde::de::IgnoredAny>,
}

/// Item id as rustdoc writes it: integers today, strings in some producers.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Id {
    Str(String),
    Int(u64),
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Str(id) => f.write_str(id),
            Self::Int(id) => write!(f, "{id}"),
        }
    }
}

/// Item kind → (markdown label, docs.rs filename prefix). `None` means the
/// kind gets no document.
fn kind_label_prefix(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "module" => ("Module", "index"),
        "struct" => ("Struct", "struct"),
        "enum" => ("Enum", "enum"),
        "union" => ("Union", "union"),
        "trait" => ("Trait", "trait"),
        "macro" => ("Macro", "macro"),
        "static" => ("Static", "static"),
        "constant" => ("Constant", "constant"),
        "function" => ("Function", "fn"),
        "type_alias" | "typedef" => ("Type Alias", "type"),
        "proc_attribute" => ("Attribute Macro", "attr"),
        "proc_derive" => ("Derive Macro", "derive"),
        _ => return None,
    })
}

fn item_markdown(index: &HashMap<String, Item>, item: &Item, label: &str, title: &str) -> String {
    let mut markdown = format!("# {label} {title}\n\n");
    if let Some(docs) = item.docs.as_deref() {
        markdown.push_str(docs.trim_end());
        markdown.push_str("\n\n");
    }
    for child_id in child_ids(index, &item.inner) {
        let Some(child) = index.get(&child_id) else {
            continue;
        };
        let Some(child_name) = child.name.as_deref() else {
            continue;
        };
        markdown.push_str("## ");
        markdown.push_str(child_name);
        markdown.push_str("\n\n");
        if let Some(docs) = child.docs.as_deref() {
            markdown.push_str(docs.trim_end());
            markdown.push_str("\n\n");
        }
    }
    cap(markdown)
}

/// Inherent impl items for structs/enums/unions, or the trait's own items.
fn child_ids(index: &HashMap<String, Item>, inner: &Inner) -> Vec<String> {
    let container = inner
        .struct_
        .as_ref()
        .or(inner.enum_.as_ref())
        .or(inner.union_.as_ref());
    if let Some(container) = container {
        let mut ids = Vec::new();
        for impl_id in &container.impls {
            let Some(item) = index.get(&impl_id.to_string()) else {
                continue;
            };
            let Some(imp) = &item.inner.impl_ else {
                continue;
            };
            if imp.trait_.is_none() {
                ids.extend(imp.items.iter().map(ToString::to_string));
            }
        }
        return ids;
    }
    inner
        .trait_
        .as_ref()
        .map(|trait_| trait_.items.iter().map(ToString::to_string).collect())
        .unwrap_or_default()
}

/// Truncate at a char boundary at [`MAX_ITEM_MARKDOWN`].
fn cap(mut markdown: String) -> String {
    if markdown.len() > MAX_ITEM_MARKDOWN {
        let mut end = MAX_ITEM_MARKDOWN;
        while !markdown.is_char_boundary(end) {
            end -= 1;
        }
        markdown.truncate(end);
    }
    markdown
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO: &str = include_str!("../../tests/fixtures/rustdoc/demo-crate.json");
    const DEMO_STRING_IDS: &str =
        include_str!("../../tests/fixtures/rustdoc/demo-crate-string-ids.json");
    const ITOA: &str = include_str!("../../tests/fixtures/rustdoc/itoa-1.0.19.json");

    fn docs_rs() -> Url {
        Url::parse("https://docs.rs/").unwrap()
    }

    fn v010() -> semver::Version {
        semver::Version::new(0, 1, 0)
    }

    fn demo_docs() -> RustdocDocs {
        rustdoc_documents(DEMO.as_bytes(), &docs_rs(), "demo-crate", &v010()).unwrap()
    }

    fn draft<'a>(docs: &'a RustdocDocs, title: &str) -> &'a DocDraft {
        docs.drafts
            .iter()
            .find(|d| d.title == title)
            .unwrap_or_else(|| panic!("no draft titled {title}"))
    }

    #[test]
    fn item_urls_follow_rustdoc_layout() {
        let docs = demo_docs();
        let urls: Vec<&str> = docs.drafts.iter().map(|d| d.url.as_str()).collect();
        for expected in [
            "https://docs.rs/demo-crate/0.1.0/demo_crate/index.html",
            "https://docs.rs/demo-crate/0.1.0/demo_crate/sync/index.html",
            "https://docs.rs/demo-crate/0.1.0/demo_crate/sync/struct.Mutex.html",
            "https://docs.rs/demo-crate/0.1.0/demo_crate/fn.spawn.html",
        ] {
            assert!(urls.contains(&expected), "{expected} missing from {urls:?}");
        }
        assert_eq!(
            rustdoc_json_url(&docs_rs(), "demo-crate", &v010()).as_str(),
            "https://docs.rs/crate/demo-crate/0.1.0/json"
        );
    }

    #[test]
    fn title_is_full_path() {
        let docs = demo_docs();
        let mutex = draft(&docs, "demo_crate::sync::Mutex");
        assert!(mutex.url.as_str().ends_with("struct.Mutex.html"));
    }

    #[test]
    fn struct_doc_includes_inherent_methods_not_trait_impls() {
        let docs = demo_docs();
        let mutex = draft(&docs, "demo_crate::sync::Mutex");
        assert!(mutex.markdown.contains("## lock"));
        assert!(
            mutex
                .markdown
                .contains("Blocks until the mutex is available.")
        );
        assert!(!mutex.markdown.contains("## fmt"));
        assert!(!mutex.markdown.contains("Formats the mutex."));
    }

    #[test]
    fn trait_doc_includes_trait_items() {
        let docs = demo_docs();
        let spawn = draft(&docs, "demo_crate::Spawn");
        assert!(spawn.markdown.contains("## spawn_task"));
        assert!(spawn.markdown.contains("Spawns a task."));
    }

    #[test]
    fn external_items_excluded() {
        let docs = demo_docs();
        assert_eq!(docs.drafts.len(), 6);
        assert!(docs.drafts.iter().all(|d| !d.title.contains("Send")));
        assert!(
            docs.drafts
                .iter()
                .all(|d| !d.url.as_str().contains("marker"))
        );
    }

    #[test]
    fn ids_as_strings_or_integers() {
        let ints = demo_docs();
        let strings = rustdoc_documents(
            DEMO_STRING_IDS.as_bytes(),
            &docs_rs(),
            "demo-crate",
            &v010(),
        )
        .unwrap();
        assert_eq!(ints.format_version, strings.format_version);
        assert_eq!(ints.drafts.len(), strings.drafts.len());
        for (a, b) in ints.drafts.iter().zip(&strings.drafts) {
            assert_eq!(
                (&a.url, &a.title, &a.markdown),
                (&b.url, &b.title, &b.markdown)
            );
        }
    }

    #[test]
    fn typedef_and_type_alias_kinds_accepted() {
        let demo = demo_docs();
        let alias = draft(&demo, "demo_crate::Alias");
        assert!(alias.url.as_str().ends_with("demo_crate/type.Alias.html"));

        let legacy = DEMO.replace("\"type_alias\"", "\"typedef\"");
        let legacy =
            rustdoc_documents(legacy.as_bytes(), &docs_rs(), "demo-crate", &v010()).unwrap();
        assert_eq!(legacy.drafts.len(), demo.drafts.len());
        assert_eq!(draft(&legacy, "demo_crate::Alias").url, alias.url);
    }

    #[test]
    fn item_markdown_capped() {
        // 300 KiB of two-byte chars, so the cap falls inside a character.
        let docs_text = "é".repeat(300 * 1024 / 2);
        let json = serde_json::json!({
            "format_version": MIN_RUSTDOC_FORMAT,
            "index": {
                "1": {
                    "name": "Big",
                    "docs": docs_text,
                    "inner": { "struct": { "impls": [] } }
                }
            },
            "paths": {
                "1": { "crate_id": 0, "path": ["demo_crate", "Big"], "kind": "struct" }
            }
        });
        let docs = rustdoc_documents(
            json.to_string().as_bytes(),
            &docs_rs(),
            "demo-crate",
            &v010(),
        )
        .unwrap();
        let markdown = &docs.drafts[0].markdown;
        assert!(markdown.len() <= MAX_ITEM_MARKDOWN);
        assert!(markdown.is_char_boundary(markdown.len()));
        assert!(std::str::from_utf8(markdown.as_bytes()).is_ok());
    }

    #[test]
    fn real_fixture_parses() {
        let version = semver::Version::new(1, 0, 19);
        let docs = rustdoc_documents(ITOA.as_bytes(), &docs_rs(), "itoa", &version).unwrap();
        assert_eq!(docs.format_version, 61);
        assert!(docs.drafts.len() >= 3);
        let buffer = draft(&docs, "itoa::Buffer");
        assert!(buffer.url.as_str().ends_with("itoa/struct.Buffer.html"));
    }

    #[test]
    fn garbage_is_error_not_panic() {
        for bad in [
            &b"{}"[..],
            &b"[1,2"[..],
            &br#"{"format_version": 60, "index": {}, "paths": {}}"#[..],
        ] {
            let err = rustdoc_documents(bad, &docs_rs(), "demo-crate", &v010()).unwrap_err();
            assert!(matches!(err, DocsError::Parse(_)), "{err:?}");
        }
    }
}
