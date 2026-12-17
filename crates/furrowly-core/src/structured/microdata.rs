//! Microdata and RDFa Lite readers. All inputs are untrusted.

use super::{Layer, MAX_STRUCTURED_ITEMS, StructuredItem};
use scraper::{ElementRef, Html, Selector};
use serde_json::{Map, Value};
use url::Url;

/// Maximum element nesting walked inside one item. Deeper markup is ignored.
const MAX_DEPTH: usize = 32;

pub fn read_microdata(html: &str, base: &Url) -> Vec<StructuredItem> {
    read(
        html,
        base,
        Layer::Microdata,
        "itemscope",
        "itemprop",
        "itemtype",
    )
}

pub fn read_rdfa(html: &str, base: &Url) -> Vec<StructuredItem> {
    read(html, base, Layer::Rdfa, "typeof", "property", "typeof")
}

fn read(
    html: &str,
    base: &Url,
    layer: Layer,
    scope_attr: &str,
    prop_attr: &str,
    type_attr: &str,
) -> Vec<StructuredItem> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse(&format!("[{scope_attr}]")).expect("static selector");
    let mut items = Vec::new();
    for el in doc.select(&sel) {
        if items.len() >= MAX_STRUCTURED_ITEMS {
            break;
        }
        if el.value().attr(prop_attr).is_some() {
            continue; // A nested item belongs to the item that names it.
        }
        let mut props = Map::new();
        collect(&el, base, &mut props, 0, prop_attr, scope_attr);
        items.push(StructuredItem {
            layer,
            types: el.value().attr(type_attr).map_or_else(Vec::new, |value| {
                value.split_whitespace().map(short_name).collect()
            }),
            props,
        });
    }
    items
}

/// Depth is capped, so hostile nesting cannot exhaust the stack.
fn collect(
    el: &ElementRef,
    base: &Url,
    props: &mut Map<String, Value>,
    depth: usize,
    prop_attr: &str,
    scope_attr: &str,
) {
    if depth >= MAX_DEPTH {
        return;
    }
    for child in el.child_elements() {
        if child.value().attr(scope_attr).is_some() {
            // A scope ends this item's properties and starts its own item.
            if let Some(names) = child.value().attr(prop_attr) {
                let mut nested = Map::new();
                collect(&child, base, &mut nested, depth + 1, prop_attr, scope_attr);
                for name in names.split_whitespace() {
                    insert(props, name, Value::Object(nested.clone()));
                }
            }
            continue;
        }
        if let Some(names) = child.value().attr(prop_attr) {
            for name in names.split_whitespace() {
                insert(props, name, Value::String(value_of(&child, base)));
            }
        }
        collect(&child, base, props, depth + 1, prop_attr, scope_attr);
    }
}

fn insert(props: &mut Map<String, Value>, name: &str, value: Value) {
    let name = short_name(name);
    match props.get_mut(&name) {
        Some(Value::Array(values)) => values.push(value),
        Some(slot) => {
            let first = std::mem::take(slot);
            *slot = Value::Array(vec![first, value]);
        }
        None => {
            props.insert(name, value);
        }
    }
}

fn value_of(el: &ElementRef, base: &Url) -> String {
    let value = el.value();
    if let Some(content) = value.attr("content") {
        return content.to_string();
    }
    match value.name() {
        "a" | "link" | "img" | "audio" | "video" | "source" => {
            if let Some(url) = value.attr("href").or_else(|| value.attr("src")) {
                return base
                    .join(url)
                    .map_or_else(|_| url.to_string(), |u| u.to_string());
            }
        }
        "time" => {
            if let Some(datetime) = value.attr("datetime") {
                return datetime.to_string();
            }
        }
        "data" | "meter" => {
            if let Some(v) = value.attr("value") {
                return v.to_string();
            }
        }
        _ => {}
    }
    let text: String = el.text().collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Last segment of a type URL or a `prefix:name` property.
fn short_name(name: &str) -> String {
    name.rsplit(['/', ':']).next().unwrap_or(name).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structured::{Layer, MAX_STRUCTURED_ITEMS};
    use serde_json::Value;
    use url::Url;

    fn base() -> Url {
        Url::parse("https://example.com/products/1").unwrap()
    }

    fn fx(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/structured/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn microdata_product_with_nested_offer() {
        let items = read_microdata(&fx("microdata.html"), &base());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].layer, Layer::Microdata);
        assert_eq!(items[0].types, ["Product"]);
        assert_eq!(items[0].props["name"], "Widget");
        assert_eq!(items[0].props["offers"]["price"], "9.50");
        assert_eq!(items[0].props["offers"]["priceCurrency"], "USD");
    }

    #[test]
    fn microdata_repeated_prop_is_array() {
        let items = read_microdata(&fx("microdata.html"), &base());
        assert_eq!(items[0].props["brand"], serde_json::json!(["Acme", "Beta"]));
    }

    #[test]
    fn microdata_urls_resolved() {
        let items = read_microdata(&fx("microdata.html"), &base());
        assert_eq!(items[0].props["image"], "https://example.com/a.png");
        assert_eq!(
            items[0].props["offers"]["availability"],
            "https://schema.org/InStock"
        );
    }

    #[test]
    fn microdata_value_sources() {
        let items = read_microdata(&fx("microdata.html"), &base());
        assert_eq!(items[0].props["releaseDate"], "2026-01-02");
        assert_eq!(items[0].props["sku"], "SKU-1");
    }

    #[test]
    fn rdfa_lite_person() {
        let items = read_rdfa(&fx("rdfa.html"), &base());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].layer, Layer::Rdfa);
        assert_eq!(items[0].types, ["Person"]);
        assert_eq!(items[0].props["name"], "Ada Lovelace");
        assert_eq!(items[0].props["url"], "https://example.com/ada");
        assert_eq!(items[0].props["address"]["addressLocality"], "London");
    }

    #[test]
    fn nested_itemprop_scope_not_top_level() {
        let items = read_microdata(&fx("microdata.html"), &base());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].types, ["Product"]);
    }

    #[test]
    fn items_capped() {
        let html = r#"<div itemscope itemtype="https://schema.org/Thing"></div>"#.repeat(300);
        assert_eq!(read_microdata(&html, &base()).len(), MAX_STRUCTURED_ITEMS);
        assert_eq!(read_rdfa(&html, &base()).len(), 0);
    }

    #[test]
    fn depth_capped() {
        let mut html = String::from(r#"<div itemscope itemtype="https://schema.org/Thing">"#);
        for i in 0..40 {
            html.push_str(&format!(r#"<div itemprop="p{i}" itemscope>"#));
        }
        html.push_str(&"</div>".repeat(40));
        html.push_str("</div>");
        let items = read_microdata(&html, &base());
        assert_eq!(items.len(), 1);
        let mut node = &items[0].props;
        let mut levels = 0;
        while let Some(next) = node
            .get(format!("p{levels}").as_str())
            .and_then(Value::as_object)
        {
            node = next;
            levels += 1;
            assert!(levels <= 64, "walk did not terminate");
        }
        assert_eq!(levels, MAX_DEPTH);
    }

    #[test]
    fn malformed_and_deep_markup_does_not_panic() {
        let deep = format!(
            r#"<div itemscope itemtype="https://schema.org/Thing"><span itemprop="a">{}x{}"#,
            "<b itemprop=\"a\">".repeat(5_000),
            "</i>".repeat(5_000)
        );
        assert!(read_microdata(&deep, &base()).len() <= MAX_STRUCTURED_ITEMS);

        let broken = r#"<div itemscope><span itemprop="a"><div itemprop="b" itemscope><p itemprop="c">x</div></span>"#;
        assert_eq!(read_microdata(broken, &base()).len(), 1);
    }
}
