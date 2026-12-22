//! Maps structured-data layers and CSS selectors onto a caller's schema.

use std::collections::BTreeMap;

use scraper::{Html, Selector};
use serde_json::{Map, Value};
use url::Url;

use super::jschema::{ExtractSchema, FieldSpec, FieldType, coerce};
use super::{Layer, Provenance, StructuredItem, jsonld, microdata, tables};

/// Selectors come from remote callers, so both the count and the length are capped.
pub const MAX_SELECTORS: usize = 32;
pub const MAX_SELECTOR_BYTES: usize = 256;
/// Collapsed text of one matched element.
pub const MAX_TEXT_CHARS: usize = 4096;
/// With an array field, `.tag` over a huge page must not build an unbounded list.
const MAX_SELECTOR_MATCHES: usize = 200;
/// Recursion through nested item props.
const MAX_ITEM_DEPTH: usize = 8;

/// Field-name groups. A schema field in a group accepts any member, dotted
/// members traversing nested objects (first array element).
const SYNONYMS: &[&[&str]] = &[
    &["title", "name", "headline", "og_title"],
    &["description", "og_description", "abstract"],
    &[
        "price",
        "offers.price",
        "offers.lowPrice",
        "product_price_amount",
    ],
    &[
        "currency",
        "priceCurrency",
        "offers.priceCurrency",
        "product_price_currency",
    ],
    &["image", "og_image", "thumbnailUrl"],
    &["url", "og_url", "mainEntityOfPage"],
    &["author", "author.name", "creator"],
    &["published", "datePublished", "article_published_time"],
    &["updated", "dateModified", "article_modified_time"],
    &["rating", "aggregateRating.ratingValue"],
    &["brand", "brand.name"],
];

#[derive(Debug, Default)]
pub struct Fill {
    pub data: Map<String, Value>,
    pub provenance: Vec<Provenance>,
    pub missing: Vec<FieldSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SelectorError {
    #[error("bad selector for field {field}: {selector}")]
    Bad { field: String, selector: String },
}

/// Every reader, strongest layer first.
pub fn read_all(html: &str, base: &Url) -> Vec<StructuredItem> {
    let mut items = jsonld::read_jsonld(html);
    items.extend(microdata::read_microdata(html, base));
    items.extend(microdata::read_rdfa(html, base));
    items.extend(jsonld::read_opengraph(html));
    items.extend(tables::read_tables(html));
    items.truncate(super::MAX_STRUCTURED_ITEMS);
    items
}

pub fn map_structured(items: &[StructuredItem], schema: &ExtractSchema, url: &Url) -> Fill {
    let mut fill = Fill::default();
    let mut ctx = Ctx {
        fields: schema.fields(),
        schema,
        url,
        fill: &mut fill,
    };
    for field in ctx.fields.iter().filter(|f| f.path.len() == 1) {
        if has_children(ctx.fields, &field.path) {
            map_composite(items, field, &mut ctx);
        } else {
            map_scalar(items, field, &mut ctx);
        }
    }
    let mut missing = Vec::new();
    for field in ctx.fields {
        if !is_filled(&ctx.fill.data, &field.path) {
            missing.push(field.clone());
        }
    }
    ctx.fill.missing = missing;
    fill
}

pub fn apply_selectors(
    html: &str,
    base: &Url,
    selectors: &BTreeMap<String, String>,
    schema: &ExtractSchema,
    fill: &mut Fill,
    url: &Url,
) -> Result<(), SelectorError> {
    if selectors.len() > MAX_SELECTORS
        && let Some((field, selector)) = selectors.iter().nth(MAX_SELECTORS)
    {
        return Err(SelectorError::Bad {
            field: field.clone(),
            selector: selector.clone(),
        });
    }
    let bad = |field: &str, selector: &str| SelectorError::Bad {
        field: field.to_owned(),
        selector: selector.to_owned(),
    };
    let fields = schema.fields();
    let mut doc = None;
    for (field_name, spec) in selectors {
        if spec.len() > MAX_SELECTOR_BYTES {
            return Err(bad(field_name, spec));
        }
        let (css, attr) = split_selector(spec);
        let selector = Selector::parse(css).map_err(|_| bad(field_name, spec))?;
        // A selector for a field the schema does not have is ignored.
        let Some(field) = fields.iter().find(|f| f.path.join(".") == *field_name) else {
            continue;
        };
        let doc = doc.get_or_insert_with(|| Html::parse_document(html));
        let is_array = matches!(field.ty, FieldType::Array(_));
        let ty = match &field.ty {
            FieldType::Array(inner) => inner.as_ref(),
            other => other,
        };
        let mut values = Vec::new();
        for el in doc.select(&selector) {
            let raw = match attr {
                Some(attr) => el
                    .value()
                    .attr(attr)
                    .map(|value| resolve_attr(base, attr, value)),
                None => Some(collapse(&el.text().collect::<String>())),
            };
            let raw = raw.unwrap_or_default();
            if raw.is_empty() {
                continue;
            }
            if let Some(value) = coerce(ty, &Value::String(raw)) {
                values.push(value);
                if !is_array || values.len() >= MAX_SELECTOR_MATCHES {
                    break;
                }
            }
        }
        if values.is_empty() {
            continue;
        }
        let value = if is_array {
            Value::Array(values)
        } else {
            values.pop().expect("non-empty")
        };
        if !schema.validate_field(&field.path, &value) {
            continue;
        }
        if set_in_map(&mut fill.data, &field.path, value) {
            fill.provenance.retain(|p| p.field != *field_name);
            fill.provenance.push(Provenance {
                field: field_name.clone(),
                layer: Layer::Selector,
                url: url.clone(),
                path: Some(spec.clone()),
                grounded: None,
            });
            fill.missing.retain(|f| f.path != field.path);
        }
    }
    Ok(())
}

struct Ctx<'a> {
    fields: &'a [FieldSpec],
    schema: &'a ExtractSchema,
    url: &'a Url,
    fill: &'a mut Fill,
}

/// First field value that coerces and validates wins, in item order.
fn map_scalar(items: &[StructuredItem], field: &FieldSpec, ctx: &mut Ctx<'_>) {
    let names = names_for(field.path.last().expect("field path"));
    for item in items {
        for (value, path) in candidates(&item.props, &names) {
            let Some(value) = coerce(&field.ty, value) else {
                continue;
            };
            if !ctx.schema.validate_field(&field.path, &value) {
                continue;
            }
            ctx.fill.data.insert(field.path[0].clone(), value);
            record(ctx, &field.path.join("."), item.layer, path);
            return;
        }
    }
}

/// Objects and arrays of objects, built from the mapped child fields only.
fn map_composite(items: &[StructuredItem], field: &FieldSpec, ctx: &mut Ctx<'_>) {
    let names = names_for(field.path.last().expect("field path"));
    let is_array = matches!(field.ty, FieldType::Array(_));
    for item in items {
        let mut found = candidates(&item.props, &names);
        if is_array {
            // A table's rows, or schema.org ItemList, are array candidates too.
            for (key, value) in &item.props {
                if matches!(normalize(key).as_str(), "rows" | "itemlistelement") {
                    found.push((value, key.clone()));
                }
            }
        }
        for (value, path) in found {
            let Some(built) = build_value(value, field, &path, 0, item.layer, ctx) else {
                continue;
            };
            if !ctx.schema.validate_field(&field.path, &built) {
                continue;
            }
            ctx.fill.data.insert(field.path[0].clone(), built);
            record(ctx, &field.path.join("."), item.layer, path);
            return;
        }
    }
}

fn build_value(
    value: &Value,
    field: &FieldSpec,
    path_prefix: &str,
    depth: usize,
    layer: Layer,
    ctx: &mut Ctx<'_>,
) -> Option<Value> {
    if depth >= MAX_ITEM_DEPTH {
        return None;
    }
    match value {
        Value::Object(map) => {
            let children = fill_children(map, &field.path, path_prefix, depth + 1, layer, ctx);
            (!children.is_empty()).then_some(Value::Object(children))
        }
        Value::Array(elements) => {
            let children: Vec<Value> = elements
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|map| {
                    let children =
                        fill_children(map, &field.path, path_prefix, depth + 1, layer, ctx);
                    (!children.is_empty()).then_some(Value::Object(children))
                })
                .collect();
            (!children.is_empty()).then_some(Value::Array(children))
        }
        _ => None,
    }
}

fn fill_children(
    props: &Map<String, Value>,
    prefix: &[String],
    path_prefix: &str,
    depth: usize,
    layer: Layer,
    ctx: &mut Ctx<'_>,
) -> Map<String, Value> {
    let mut out = Map::new();
    if depth >= MAX_ITEM_DEPTH {
        return out;
    }
    for field in ctx
        .fields
        .iter()
        .filter(|f| f.path.len() == prefix.len() + 1 && f.path.starts_with(prefix))
    {
        let names = names_for(field.path.last().expect("field path"));
        for (value, path) in candidates(props, &names) {
            if has_children(ctx.fields, &field.path) {
                let Some(built) = build_value(
                    value,
                    field,
                    &join_path(path_prefix, &path),
                    depth + 1,
                    layer,
                    ctx,
                ) else {
                    continue;
                };
                if !ctx.schema.validate_field(&field.path, &built) {
                    continue;
                }
                out.insert(field.path.last().expect("field path").clone(), built);
                record(
                    ctx,
                    &field.path.join("."),
                    layer,
                    join_path(path_prefix, &path),
                );
                break;
            }
            let Some(coerced) = coerce(&field.ty, value) else {
                continue;
            };
            if !ctx.schema.validate_field(&field.path, &coerced) {
                continue;
            }
            out.insert(field.path.last().expect("field path").clone(), coerced);
            record(
                ctx,
                &field.path.join("."),
                layer,
                join_path(path_prefix, &path),
            );
            break;
        }
    }
    out
}

fn record(ctx: &mut Ctx<'_>, field: &str, layer: Layer, path: String) {
    if ctx.fill.provenance.iter().any(|p| p.field == field) {
        return;
    }
    ctx.fill.provenance.push(Provenance {
        field: field.to_owned(),
        layer,
        url: ctx.url.clone(),
        path: Some(path),
        grounded: None,
    });
}

fn join_path(prefix: &str, path: &str) -> String {
    if prefix.is_empty() {
        path.to_owned()
    } else {
        format!("{prefix}.{path}")
    }
}

fn has_children(fields: &[FieldSpec], prefix: &[String]) -> bool {
    fields
        .iter()
        .any(|f| f.path.len() > prefix.len() && f.path.starts_with(prefix))
}

pub(crate) fn is_filled(data: &Map<String, Value>, path: &[String]) -> bool {
    data.get(&path[0])
        .is_some_and(|value| path.len() == 1 || has_path(value, &path[1..]))
}

fn has_path(value: &Value, path: &[String]) -> bool {
    match value {
        Value::Object(map) => map
            .get(&path[0])
            .is_some_and(|value| path.len() == 1 || has_path(value, &path[1..])),
        Value::Array(elements) => elements.iter().any(|value| has_path(value, path)),
        _ => false,
    }
}

/// Writes a top-level field, or a nested field inside an existing object or
/// array of objects. Returns false when the parent was never mapped.
fn set_in_map(map: &mut Map<String, Value>, path: &[String], value: Value) -> bool {
    if path.len() == 1 {
        map.insert(path[0].clone(), value);
        return true;
    }
    let Some(parent) = map.get_mut(&path[0]) else {
        return false;
    };
    set_in_value(parent, &path[1..], value)
}

fn set_in_value(parent: &mut Value, path: &[String], value: Value) -> bool {
    match parent {
        Value::Object(map) => {
            if path.len() == 1 {
                map.insert(path[0].clone(), value);
                true
            } else {
                map.get_mut(&path[0])
                    .is_some_and(|child| set_in_value(child, &path[1..], value))
            }
        }
        Value::Array(elements) => {
            let mut wrote = false;
            for element in elements {
                if set_in_value(element, path, value.clone()) {
                    wrote = true;
                }
            }
            wrote
        }
        _ => false,
    }
}

fn split_selector(spec: &str) -> (&str, Option<&str>) {
    if let Some((css, attr)) = spec.rsplit_once('@') {
        let css = css.trim_end();
        let attr_ok = !attr.is_empty()
            && attr
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'));
        if attr_ok && css.len() < spec.len() - attr.len() {
            return (css, Some(attr));
        }
    }
    (spec.trim(), None)
}

fn resolve_attr(base: &Url, attr: &str, value: &str) -> String {
    if matches!(attr, "href" | "src") {
        base.join(value)
            .map_or_else(|_| value.to_owned(), |url| url.to_string())
    } else {
        value.to_owned()
    }
}

fn collapse(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(MAX_TEXT_CHARS).collect()
}

fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

type Names = (Vec<String>, Vec<Vec<String>>);

/// Plain normalised names, plus dotted synonyms split into normalised segments.
fn names_for(field: &str) -> Names {
    let field = normalize(field);
    let mut plain = vec![field.clone()];
    let mut dotted = Vec::new();
    for group in SYNONYMS {
        if !group.iter().any(|name| normalize(name) == field) {
            continue;
        }
        for name in group.iter() {
            plain.push(normalize(name));
            if name.contains('.') {
                dotted.push(name.split('.').map(normalize).collect());
            }
        }
    }
    plain.sort();
    plain.dedup();
    (plain, dotted)
}

/// Matching props at the item root first, then one level down, in prop order.
fn candidates<'a>(props: &'a Map<String, Value>, names: &Names) -> Vec<(&'a Value, String)> {
    let (plain, dotted) = names;
    let matches = |key: &str| plain.iter().any(|name| name == &normalize(key));
    let mut out = Vec::new();
    for (key, value) in props {
        if matches(key) {
            out.push((value, key.clone()));
        }
    }
    for (key, value) in props {
        let nested = match value {
            Value::Object(map) => Some(map),
            Value::Array(elements) => elements.first().and_then(Value::as_object),
            _ => None,
        };
        if let Some(map) = nested {
            // Do not let author/publisher/creator sub-object names masquerade as the page's title/name.
            let is_attribution = matches!(
                normalize(key).as_str(),
                "author"
                    | "publisher"
                    | "creator"
                    | "editor"
                    | "copyrightholder"
                    | "maintainer"
                    | "provider"
                    | "sourceorganization"
            );
            for (child, value) in map {
                if matches(child)
                    && !(is_attribution
                        && matches!(normalize(child).as_str(), "name" | "title" | "headline"))
                {
                    out.push((value, format!("{key}.{child}")));
                }
            }
        }
    }
    for segments in dotted {
        if let Some((value, path)) = traverse(props, segments) {
            out.push((value, path));
        }
    }
    out
}

fn traverse<'a>(props: &'a Map<String, Value>, segments: &[String]) -> Option<(&'a Value, String)> {
    let mut props = props;
    let mut path = String::new();
    for (i, segment) in segments.iter().enumerate() {
        let (key, value) = props.iter().find(|(key, _)| normalize(key) == *segment)?;
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(key);
        if i + 1 == segments.len() {
            return Some((value, path));
        }
        props = match value {
            Value::Object(map) => map,
            Value::Array(elements) => elements.first()?.as_object()?,
            _ => return None,
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn url() -> Url {
        Url::parse("https://example.com/p/1").unwrap()
    }

    fn fx(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/structured/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn schema(v: Value) -> ExtractSchema {
        ExtractSchema::parse(&v).unwrap()
    }

    fn fill(html: &str, v: Value) -> Fill {
        map_structured(&read_all(html, &url()), &schema(v), &url())
    }

    fn prov<'a>(fill: &'a Fill, field: &str) -> &'a Provenance {
        fill.provenance
            .iter()
            .find(|p| p.field == field)
            .unwrap_or_else(|| panic!("no provenance for {field}"))
    }

    #[test]
    fn product_fields_from_jsonld() {
        let f = fill(
            &fx("product.html"),
            json!({"type": "object", "properties": {
                "name": {"type": "string"},
                "price": {"type": "number"},
                "currency": {"type": "string"}
            }}),
        );
        assert_eq!(f.data["name"], "Widget");
        assert_eq!(f.data["price"], 19.99);
        assert_eq!(f.data["currency"], "USD");
        let p = prov(&f, "price");
        assert_eq!(p.layer, Layer::JsonLd);
        assert_eq!(p.path.as_deref(), Some("offers.price"));
        assert_eq!(p.url, url());
        assert!(f.missing.is_empty());
    }

    #[test]
    fn falls_back_to_microdata_then_opengraph() {
        let f = fill(
            &fx("microdata.html"),
            json!({"type": "object", "properties": {
                "price": {"type": "number"},
                "currency": {"type": "string"}
            }}),
        );
        assert_eq!(f.data["price"], 9.5);
        assert_eq!(f.data["currency"], "USD");
        assert_eq!(prov(&f, "price").layer, Layer::Microdata);

        let f = fill(
            &fx("article.html"),
            json!({"type": "object", "properties": {"image": {"type": "string"}}}),
        );
        assert_eq!(f.data["image"], "https://example.com/og.png");
        assert_eq!(prov(&f, "image").layer, Layer::OpenGraph);
        assert_eq!(prov(&f, "image").path.as_deref(), Some("og_image"));
    }

    #[test]
    fn table_rows_fill_array_of_objects() {
        let f = fill(
            &fx("tables.html"),
            json!({"type": "object", "properties": {"plans": {
                "type": "array",
                "items": {"type": "object", "properties": {
                    "name": {"type": "string"},
                    "price": {"type": "number"}
                }}
            }}}),
        );
        let plans = f.data["plans"].as_array().unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0]["name"], "Widget");
        assert_eq!(plans[0]["price"], 10.0);
        assert_eq!(plans[1]["name"], "Gadget");
        assert_eq!(plans[1]["price"], 12.0);
    }

    #[test]
    fn uncoercible_candidate_skipped() {
        let html = r#"<!doctype html><html><body>
            <script type="application/ld+json">
              {"@type": "Product", "name": "A", "offers": {"price": "call us"}}
            </script>
            <div itemscope itemtype="https://schema.org/Product">
              <div itemprop="offers" itemscope>
                <meta itemprop="price" content="9.5">
              </div>
            </div>
        </body></html>"#;
        let f = fill(
            html,
            json!({"type": "object", "properties": {"price": {"type": "number"}}}),
        );
        assert_eq!(f.data["price"], 9.5);
        assert_eq!(prov(&f, "price").layer, Layer::Microdata);
    }

    #[test]
    fn selector_overrides_structured() {
        let html = fx("product.html").replace(
            "</body>",
            r#"<span class="sale-price"> 12.50 </span></body>"#,
        );
        let mut f = fill(
            &html,
            json!({"type": "object", "properties": {
                "name": {"type": "string"},
                "price": {"type": "number"}
            }}),
        );
        let selectors = BTreeMap::from([("price".to_string(), ".sale-price".to_string())]);
        apply_selectors(
            &html,
            &url(),
            &selectors,
            &schema(json!({
                "type": "object",
                "properties": {"name": {"type": "string"}, "price": {"type": "number"}}
            })),
            &mut f,
            &url(),
        )
        .unwrap();
        assert_eq!(f.data["price"], 12.5);
        assert_eq!(f.data["name"], "Widget");
        assert_eq!(prov(&f, "price").layer, Layer::Selector);
        assert_eq!(prov(&f, "price").path.as_deref(), Some(".sale-price"));
    }

    #[test]
    fn selector_attr_and_bad_selector() {
        let html = r#"<a class="dl" href="/deal">Deal</a>"#;
        let mut f = fill(
            html,
            json!({"type": "object", "properties": {"url": {"type": "string"}}}),
        );
        apply_selectors(
            html,
            &url(),
            &BTreeMap::from([("url".to_string(), "a.dl @href".to_string())]),
            &schema(json!({"type": "object", "properties": {"url": {"type": "string"}}})),
            &mut f,
            &url(),
        )
        .unwrap();
        assert_eq!(f.data["url"], "https://example.com/deal");

        let err = apply_selectors(
            html,
            &url(),
            &BTreeMap::from([("url".to_string(), "div[".to_string())]),
            &schema(json!({"type": "object", "properties": {"url": {"type": "string"}}})),
            &mut f,
            &url(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            SelectorError::Bad {
                field: "url".into(),
                selector: "div[".into()
            }
        );
    }

    #[test]
    fn missing_lists_unfilled_fields() {
        let f = fill(
            &fx("product.html"),
            json!({"type": "object", "properties": {
                "name": {"type": "string"},
                "price": {"type": "number"},
                "rating": {"type": "number"}
            }}),
        );
        assert_eq!(f.missing.len(), 1);
        assert_eq!(f.missing[0].path, ["rating"]);
    }

    #[test]
    fn selector_array_takes_all_matches() {
        let html =
            r#"<span class="tag">a</span><span class="tag">b</span><span class="tag">c</span>"#;
        let schema = schema(json!({"type": "object", "properties": {
            "tags": {"type": "array", "items": {"type": "string"}}
        }}));
        let mut f = map_structured(&read_all(html, &url()), &schema, &url());
        apply_selectors(
            html,
            &url(),
            &BTreeMap::from([("tags".to_string(), ".tag".to_string())]),
            &schema,
            &mut f,
            &url(),
        )
        .unwrap();
        assert_eq!(f.data["tags"], json!(["a", "b", "c"]));
    }

    #[test]
    fn selector_count_and_length_capped() {
        let html = "<div>x</div>";
        let schema = schema(json!({"type": "object", "properties": {"a": {"type": "string"}}}));
        let mut f = map_structured(&read_all(html, &url()), &schema, &url());
        let many: BTreeMap<String, String> = (0..MAX_SELECTORS + 1)
            .map(|i| (format!("a{i}"), "div".to_string()))
            .collect();
        assert!(matches!(
            apply_selectors(html, &url(), &many, &schema, &mut f, &url()),
            Err(SelectorError::Bad { .. })
        ));
        let long = format!(".{}", "x".repeat(MAX_SELECTOR_BYTES));
        assert!(matches!(
            apply_selectors(
                html,
                &url(),
                &BTreeMap::from([("a".to_string(), long.clone())]),
                &schema,
                &mut f,
                &url()
            ),
            Err(SelectorError::Bad { selector, .. }) if selector == long
        ));
    }

    #[test]
    fn selector_text_capped() {
        let long = "y".repeat(MAX_TEXT_CHARS + 100);
        let html = format!(r#"<div class="t">{long}</div>"#);
        let schema = schema(json!({"type": "object", "properties": {"a": {"type": "string"}}}));
        let mut f = map_structured(&read_all(&html, &url()), &schema, &url());
        apply_selectors(
            &html,
            &url(),
            &BTreeMap::from([("a".to_string(), ".t".to_string())]),
            &schema,
            &mut f,
            &url(),
        )
        .unwrap();
        assert_eq!(
            f.data["a"].as_str().unwrap().chars().count(),
            MAX_TEXT_CHARS
        );
    }

    #[test]
    fn hostile_html_does_not_panic() {
        let html = format!(
            "<table><tr><th>A<th>B<tr><td>1<td>2<div itemscope itemprop=x \
             itemtype='https://schema.org/Thing'>{}{}",
            "<script type=\"application/ld+json\">{".repeat(20),
            "<a href='/[".repeat(50)
        );
        let f = map_structured(
            &read_all(&html, &url()),
            &schema(json!({"type": "object", "properties": {
                "name": {"type": "string"},
                "plans": {"type": "array", "items": {"type": "object", "properties": {
                    "name": {"type": "string"}
                }}}
            }})),
            &url(),
        );
        assert!(f.data.get("name").is_none());
    }

    #[test]
    fn root_name_beats_author_and_publisher_name() {
        let html = r#"<html><head><script type="application/ld+json">{
            "@context": "https://schema.org",
            "@type": "Article",
            "author": {"@type": "Organization", "name": "Contributors to Wikimedia projects"},
            "publisher": {"@type": "Organization", "name": "Wikimedia Foundation, Inc."},
            "name": "Okapi BM25",
            "url": "https://en.wikipedia.org/wiki/Okapi_BM25"
        }</script></head><body></body></html>"#;
        let wiki = Url::parse("https://en.wikipedia.org/wiki/Okapi_BM25").unwrap();
        let f = map_structured(
            &read_all(html, &wiki),
            &schema(json!({"type": "object", "properties": {
                "name": {"type": "string"},
                "url": {"type": "string"}
            }})),
            &wiki,
        );
        assert_eq!(f.data["name"], "Okapi BM25");
        assert_eq!(f.data["url"], "https://en.wikipedia.org/wiki/Okapi_BM25");
    }

    #[test]
    fn attribution_name_never_fills_missing_title() {
        let html = r#"<html><head><script type="application/ld+json">{
            "@context": "https://schema.org",
            "@type": "Article",
            "author": {"@type": "Organization", "name": "Contributors to Wikimedia projects"},
            "publisher": {"@type": "Organization", "name": "Wikimedia Foundation, Inc."},
            "url": "https://en.wikipedia.org/wiki/Okapi_BM25"
        }</script></head><body></body></html>"#;
        let wiki = Url::parse("https://en.wikipedia.org/wiki/Okapi_BM25").unwrap();
        let f = map_structured(
            &read_all(html, &wiki),
            &schema(json!({"type": "object", "properties": {
                "name": {"type": "string"},
                "url": {"type": "string"}
            }})),
            &wiki,
        );
        assert!(f.data.get("name").is_none());
    }
}
