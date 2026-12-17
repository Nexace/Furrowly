//! JSON-LD and OpenGraph readers. All inputs are untrusted.

use super::{Layer, MAX_JSONLD_BYTES, MAX_STRUCTURED_ITEMS, StructuredItem};
use scraper::{Html, Selector};
use serde_json::{Map, Value};

pub fn read_jsonld(html: &str) -> Vec<StructuredItem> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse(r#"script[type="application/ld+json"]"#).expect("static selector");
    let mut items = Vec::new();
    for el in doc.select(&sel) {
        let text: String = el.text().collect();
        // Cap before parsing: serde_json's recursion limit then bounds nesting too.
        if text.len() > MAX_JSONLD_BYTES {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        push_value(&value, &mut items);
        if items.len() >= MAX_STRUCTURED_ITEMS {
            break;
        }
    }
    items
}

pub fn read_opengraph(html: &str) -> Vec<StructuredItem> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("meta").expect("static selector");
    let mut props = Map::new();
    let mut og_type = None;
    for el in doc.select(&sel) {
        let el = el.value();
        let Some(key) = el.attr("property").or_else(|| el.attr("name")) else {
            continue;
        };
        let Some(content) = el.attr("content") else {
            continue;
        };
        let key = key.to_ascii_lowercase();
        if !["og:", "article:", "product:", "twitter:"]
            .iter()
            .any(|p| key.starts_with(p))
        {
            continue;
        }
        if key == "og:type" {
            og_type = Some(content.to_string());
        }
        props.insert(key.replace(':', "_"), Value::String(content.to_string()));
    }
    if props.is_empty() {
        return Vec::new();
    }
    vec![StructuredItem {
        layer: Layer::OpenGraph,
        types: og_type.into_iter().collect(),
        props,
    }]
}

fn push_value(value: &Value, items: &mut Vec<StructuredItem>) {
    match value {
        Value::Array(members) => members.iter().for_each(|m| push_object(m, items)),
        Value::Object(map) => match map.get("@graph") {
            Some(Value::Array(members)) => members.iter().for_each(|m| push_object(m, items)),
            _ => push_object(value, items),
        },
        _ => {}
    }
}

fn push_object(value: &Value, items: &mut Vec<StructuredItem>) {
    if items.len() >= MAX_STRUCTURED_ITEMS {
        return;
    }
    let Value::Object(map) = value else {
        return;
    };
    items.push(StructuredItem {
        layer: Layer::JsonLd,
        types: map.get("@type").map(type_names).unwrap_or_default(),
        props: map.clone(),
    });
}

fn type_names(value: &Value) -> Vec<String> {
    match value {
        Value::String(s) => vec![short_type(s)],
        Value::Array(values) => values
            .iter()
            .filter_map(Value::as_str)
            .map(short_type)
            .collect(),
        _ => Vec::new(),
    }
}

fn short_type(name: &str) -> String {
    name.rsplit("schema.org/")
        .next()
        .unwrap_or(name)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fx(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/structured/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn product_jsonld() {
        let items = read_jsonld(&fx("product.html"));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].layer, Layer::JsonLd);
        assert_eq!(items[0].types, ["Product"]);
        assert_eq!(items[0].props["offers"]["price"], "19.99");
    }

    #[test]
    fn article_type_array_strips_schema_prefix() {
        let items = read_jsonld(&fx("article.html"));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].types, ["Article", "BlogPosting"]);
    }

    #[test]
    fn graph_members_split() {
        let items = read_jsonld(&fx("graph.html"));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].types, ["Article"]);
        assert_eq!(items[1].types, ["Organization"]);
    }

    #[test]
    fn broken_jsonld_is_skipped_not_fatal() {
        let items = read_jsonld(&fx("broken-jsonld.html"));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].types, ["Article"]);
    }

    #[test]
    fn oversized_block_skipped() {
        let big = format!(
            r#"<script type="application/ld+json">{{"@type":"Product","x":"{}"}}</script>"#,
            "x".repeat(MAX_JSONLD_BYTES)
        );
        let ok = r#"<script type="application/ld+json">{"@type":"Product"}</script>"#;
        let items = read_jsonld(&format!("{big}{ok}"));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].types, ["Product"]);
    }

    #[test]
    fn deeply_nested_json_does_not_panic() {
        let json = format!("{}1{}", "[".repeat(2_000), "]".repeat(2_000));
        let html = format!(r#"<script type="application/ld+json">{json}</script>"#);
        assert!(read_jsonld(&html).is_empty());
    }

    #[test]
    fn items_capped() {
        let block = r#"<script type="application/ld+json">{"@type":"Thing"}</script>"#.repeat(300);
        assert_eq!(read_jsonld(&block).len(), MAX_STRUCTURED_ITEMS);
    }

    #[test]
    fn opengraph_keys() {
        let items = read_opengraph(&fx("article.html"));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].layer, Layer::OpenGraph);
        assert_eq!(items[0].types, ["article"]);
        assert_eq!(items[0].props["og_title"], "Example article");
        assert_eq!(items[0].props["og_image"], "https://example.com/og.png");
        assert_eq!(
            items[0].props["article_published_time"],
            "2026-01-02T03:04:05Z"
        );
        assert!(read_opengraph("<html><body>hi</body></html>").is_empty());
    }

    #[test]
    fn layer_serde_names() {
        assert_eq!(
            serde_json::to_string(&Layer::JsonLd).unwrap(),
            r#""json-ld""#
        );
        assert_eq!(
            serde_json::to_string(&Layer::OpenGraph).unwrap(),
            r#""opengraph""#
        );
    }
}
