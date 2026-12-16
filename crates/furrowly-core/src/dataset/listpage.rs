//! Spots pages that hold a list of entities (ItemList, repeated typed items, a header table)
//! and turns each entity into a row candidate. Page content is untrusted.

use std::collections::{BTreeMap, HashSet};

use scraper::{Html, Selector};
use serde_json::{Map, Value};
use url::Url;

use super::rows::{CellSource, PageRows, RowCandidate, normalize_key};
use crate::structured::jschema::ExtractSchema;
use crate::structured::mapping::{map_structured, read_all};
use crate::structured::{Layer, StructuredItem};
use crate::urlnorm::{canonicalize, host_key};

pub const MAX_LIST_LINKS: usize = 100;
const MAX_ENTITIES: usize = 1_000;
const MIN_LIST_ITEMS: usize = 3;
/// Types that repeat on ordinary pages without being the page's list.
const NOT_LISTS: &[&str] = &[
    "ListItem",
    "ItemList",
    "BreadcrumbList",
    "ImageObject",
    "SiteNavigationElement",
];

/// `None` when the page has no list shape (the job then extracts it as one entity).
pub fn page_rows(html: &str, base: &Url, schema: &ExtractSchema, key: &str) -> Option<PageRows> {
    let items = read_all(html, base);
    let (entities, kind) = list_entities(&items)?;
    let rows: Vec<RowCandidate> = entities
        .iter()
        .take(MAX_ENTITIES)
        .filter_map(|e| candidate(e, schema, key, base))
        .collect();
    // Repeated typed items and tables also occur on entity pages (reviews, spec sheets):
    // only an explicit ItemList is trusted without keyed rows.
    if kind != ListKind::ItemList && rows.len() < MIN_LIST_ITEMS {
        return None;
    }
    let entity_urls: Vec<&str> = if kind == ListKind::Table {
        Vec::new()
    } else {
        entities
            .iter()
            .take(MAX_ENTITIES)
            .filter_map(|e| e.props.get("url").and_then(Value::as_str))
            .collect()
    };
    Some(PageRows {
        url: base.clone(),
        list_page: true,
        rows,
        links: same_host_links(html, base, kind == ListKind::Table, &entity_urls),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListKind {
    ItemList,
    Typed,
    Table,
}

fn candidate(
    entity: &StructuredItem,
    schema: &ExtractSchema,
    key: &str,
    base: &Url,
) -> Option<RowCandidate> {
    let fill = map_structured(std::slice::from_ref(entity), schema, base);
    fill.data.get(key).and_then(normalize_key)?;
    let mut sources = BTreeMap::new();
    for p in &fill.provenance {
        let top = p.field.split('.').next().unwrap_or(&p.field).to_owned();
        sources.entry(top).or_insert_with(|| CellSource {
            url: p.url.clone(),
            layer: p.layer,
        });
    }
    Some(RowCandidate {
        values: fill.data,
        sources,
    })
}

/// The entities of the first list shape found, and which shape it was.
fn list_entities(items: &[StructuredItem]) -> Option<(Vec<StructuredItem>, ListKind)> {
    let has_type = |i: &StructuredItem, t: &str| i.types.iter().any(|x| x == t);
    // JSON-LD ItemList: each itemListElement, or the `item` inside a ListItem.
    for list in items
        .iter()
        .filter(|i| i.layer == Layer::JsonLd && has_type(i, "ItemList"))
    {
        let elements = match list.props.get("itemListElement") {
            Some(Value::Array(a)) => a.iter().collect(),
            Some(v @ Value::Object(_)) => vec![v],
            _ => Vec::new(),
        };
        let entities: Vec<_> = elements
            .into_iter()
            .take(MAX_ENTITIES)
            .filter_map(list_element)
            .collect();
        if !entities.is_empty() {
            return Some((entities, ListKind::ItemList));
        }
    }
    // Three or more items of one type.
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for i in items
        .iter()
        .filter(|i| matches!(i.layer, Layer::JsonLd | Layer::Microdata | Layer::Rdfa))
    {
        let Some(t) = i.types.first().map(String::as_str) else {
            continue;
        };
        if NOT_LISTS.contains(&t) {
            continue;
        }
        match counts.iter_mut().find(|(n, _)| *n == t) {
            Some((_, c)) => *c += 1,
            None => counts.push((t, 1)),
        }
    }
    let best = counts.iter().filter(|(_, c)| *c >= MIN_LIST_ITEMS).fold(
        None::<(&str, usize)>,
        |b, &(t, c)| match b {
            Some((_, bc)) if bc >= c => b,
            _ => Some((t, c)),
        },
    );
    if let Some((t, _)) = best {
        let entities = items
            .iter()
            .filter(|i| i.types.first().map(String::as_str) == Some(t))
            .filter(|i| matches!(i.layer, Layer::JsonLd | Layer::Microdata | Layer::Rdfa))
            .cloned()
            .collect();
        return Some((entities, ListKind::Typed));
    }
    // A header-row table with enough rows.
    for table in items.iter().filter(|i| i.layer == Layer::Table) {
        let Some(Value::Array(rows)) = table.props.get("rows") else {
            continue;
        };
        if rows.len() < MIN_LIST_ITEMS {
            continue;
        }
        let entities = rows
            .iter()
            .filter_map(Value::as_object)
            .map(|props| StructuredItem {
                layer: Layer::Table,
                types: vec!["Row".into()],
                props: props.clone(),
            })
            .collect();
        return Some((entities, ListKind::Table));
    }
    None
}

fn list_element(v: &Value) -> Option<StructuredItem> {
    let outer = v.as_object()?;
    let props: Map<String, Value> = match outer.get("item") {
        Some(Value::Object(inner)) => inner.clone(),
        Some(Value::String(url)) => {
            let mut p = outer.clone();
            p.entry("url").or_insert_with(|| Value::String(url.clone()));
            p
        }
        _ => outer.clone(),
    };
    let types = match props.get("@type") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    };
    Some(StructuredItem {
        layer: Layer::JsonLd,
        types,
        props,
    })
}

/// Same-host links, canonicalized and deduped, at most `MAX_LIST_LINKS`: the entities' own
/// urls first (so navigation cannot crowd them out), then `<a href>` links. Those are taken
/// from tables when the list is a table and they hold links, else from the whole page.
fn same_host_links(html: &str, base: &Url, prefer_tables: bool, entity_urls: &[&str]) -> Vec<Url> {
    let me = canonicalize(base.as_str()).ok();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut add = |href: &str, out: &mut Vec<Url>| {
        let Some(url) = base
            .join(href)
            .ok()
            .and_then(|u| canonicalize(u.as_str()).ok())
        else {
            return;
        };
        if host_key(&url) == host_key(base) && Some(&url) != me.as_ref() && seen.insert(url.clone())
        {
            out.push(url);
        }
    };
    for href in entity_urls {
        if out.len() >= MAX_LIST_LINKS {
            return out;
        }
        add(href, &mut out);
    }
    let doc = Html::parse_document(html);
    let mut scan = |css: &str, out: &mut Vec<Url>| {
        let Ok(sel) = Selector::parse(css) else {
            return;
        };
        for href in doc.select(&sel).filter_map(|a| a.value().attr("href")) {
            if out.len() >= MAX_LIST_LINKS {
                break;
            }
            add(href, out);
        }
    };
    let before = out.len();
    if prefer_tables {
        scan("table a[href]", &mut out);
    }
    if out.len() == before {
        scan("a[href]", &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> ExtractSchema {
        ExtractSchema::parse(&json!({"type":"object","properties":{
            "name":{"type":"string"},"url":{"type":"string"},"city":{"type":"string"}}}))
        .unwrap()
    }

    fn base() -> Url {
        Url::parse("https://list.example/startups").unwrap()
    }

    fn itemlist(entries: &[Value]) -> String {
        let els: Vec<Value> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| json!({"@type":"ListItem","position":i+1,"item":e}))
            .collect();
        let ld = json!({"@context":"https://schema.org","@type":"ItemList","itemListElement":els});
        format!(r#"<html><body><script type="application/ld+json">{ld}</script></body></html>"#)
    }

    #[test]
    fn itemlist_jsonld_rows() {
        let html = itemlist(&[
            json!({"@type":"Organization","name":"Acme","url":"https://acme.io"}),
            json!({"@type":"Organization","name":"Globex","url":"https://globex.io"}),
            json!({"@type":"Organization","name":"Initech","url":"https://initech.io"}),
        ]);
        let p = page_rows(&html, &base(), &schema(), "name").unwrap();
        assert!(p.list_page);
        assert_eq!(p.rows.len(), 3);
        assert_eq!(p.rows[1].values["name"], json!("Globex"));
        assert_eq!(p.rows[1].values["url"], json!("https://globex.io"));
        assert_eq!(p.rows[1].sources["name"].layer, Layer::JsonLd);
        assert_eq!(p.rows[1].sources["name"].url, base());
    }

    #[test]
    fn three_same_type_items_are_a_list() {
        let ld: Vec<Value> = ["A", "B", "C"]
            .iter()
            .map(|n| json!({"@type":"Organization","name":n}))
            .collect();
        let html = format!(
            r#"<script type="application/ld+json">{}</script>"#,
            Value::Array(ld)
        );
        assert_eq!(
            page_rows(&html, &base(), &schema(), "name")
                .unwrap()
                .rows
                .len(),
            3
        );
        let two = format!(
            r#"<script type="application/ld+json">{}</script>"#,
            json!([{"@type":"Organization","name":"A"},{"@type":"Organization","name":"B"}])
        );
        assert!(page_rows(&two, &base(), &schema(), "name").is_none());
    }

    #[test]
    fn header_table_rows() {
        let html = r#"<table><tr><th>Name</th><th>City</th></tr>
            <tr><td><a href="/c/acme">Acme</a></td><td>Berlin</td></tr>
            <tr><td>Globex</td><td>Paris</td></tr>
            <tr><td>Initech</td><td>Rome</td></tr>
            <tr><td>Hooli</td><td>Oslo</td></tr></table>
            <a href="/about">About</a>"#;
        let p = page_rows(html, &base(), &schema(), "name").unwrap();
        assert_eq!(p.rows.len(), 4);
        assert_eq!(p.rows[3].values["city"], json!("Oslo"));
        assert_eq!(p.rows[0].sources["city"].layer, Layer::Table);
        // table list: links come from the table, not the rest of the page
        assert_eq!(
            p.links,
            vec![Url::parse("https://list.example/c/acme").unwrap()]
        );
        let short = "<table><tr><th>Name</th></tr><tr><td>A</td></tr><tr><td>B</td></tr></table>";
        assert!(page_rows(short, &base(), &schema(), "name").is_none());
    }

    #[test]
    fn single_product_page_is_not_a_list() {
        let html = r#"<script type="application/ld+json">
            {"@type":"Product","name":"Widget","offers":{"@type":"Offer","price":"9"}}</script>"#;
        assert!(page_rows(html, &base(), &schema(), "name").is_none());
    }

    #[test]
    fn rows_without_key_dropped() {
        let html = itemlist(&[
            json!({"@type":"Organization","name":"Acme"}),
            json!({"@type":"Organization","url":"https://nameless.io"}),
            json!({"@type":"Organization","name":"  "}),
            json!({"@type":"Organization","name":"Initech"}),
        ]);
        let p = page_rows(&html, &base(), &schema(), "name").unwrap();
        assert_eq!(p.rows.len(), 2);
    }

    #[test]
    fn list_page_links_capped_at_100() {
        let mut html = itemlist(&[
            json!({"@type":"Organization","name":"A"}),
            json!({"@type":"Organization","name":"B"}),
            json!({"@type":"Organization","name":"C"}),
        ]);
        html.push_str(
            r##"<a href="https://other.example/x">off</a><a href="#top">self</a>
            <a href="mailto:a@b.c">mail</a><a href="/c/0?utm_source=x">dup</a>"##,
        );
        for i in 0..5_000 {
            html.push_str(&format!(r#"<a href="/c/{i}">c</a>"#));
            html.push_str(&format!(r#"<a href="https://off.example/{i}">o</a>"#));
        }
        let start = std::time::Instant::now();
        let p = page_rows(&html, &base(), &schema(), "name").unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(30));
        assert_eq!(p.links.len(), 100);
        assert!(p.links.iter().all(|u| u.host_str() == Some("list.example")));
        let unique: HashSet<_> = p.links.iter().collect();
        assert_eq!(unique.len(), 100);
        assert_eq!(p.links[0].as_str(), "https://list.example/c/0");
    }

    #[test]
    fn entity_page_with_repeated_items_is_not_a_list() {
        let graph = json!({"@context":"https://schema.org","@graph":[
            {"@type":"Product","name":"Widget"},
            {"@type":"Review","reviewBody":"great","author":"x"},
            {"@type":"Review","reviewBody":"fine","author":"y"},
            {"@type":"Review","reviewBody":"ok","author":"z"},
            {"@type":"Person","name":"Ann"},
            {"@type":"Person","name":"Bob"},
            {"@type":"Person","jobTitle":"nameless"}]});
        let html = format!(r#"<script type="application/ld+json">{graph}</script>"#);
        assert!(page_rows(&html, &base(), &schema(), "name").is_none());
        let specs = "<table><tr><th>Feature</th><th>Value</th></tr><tr><td>Weight</td><td>1kg</td></tr>\
            <tr><td>Width</td><td>3cm</td></tr><tr><td>Color</td><td>red</td></tr></table>";
        assert!(page_rows(specs, &base(), &schema(), "name").is_none());
    }

    #[test]
    fn entity_links_come_before_nav_links() {
        let mut html: String = (0..300)
            .map(|i| format!(r#"<a href="/nav/{i}">n</a>"#))
            .collect();
        html.push_str(&itemlist(&[
            json!({"@type":"Organization","name":"A","url":"https://list.example/org/a"}),
            json!({"@type":"Organization","name":"B","url":"https://list.example/org/b"}),
            json!({"@type":"Organization","name":"C","url":"https://other.example/c"}),
        ]));
        let p = page_rows(&html, &base(), &schema(), "name").unwrap();
        assert_eq!(p.links.len(), 100);
        assert_eq!(p.links[0].as_str(), "https://list.example/org/a");
        assert_eq!(p.links[1].as_str(), "https://list.example/org/b");
        assert_eq!(p.links[2].as_str(), "https://list.example/nav/0");
    }
}
