//! CSV and JSON export. Cell text is page-derived, so CSV cells are guarded against
//! spreadsheet formula injection.

use std::io::{self, Write};

use serde_json::Value;

use super::rows::Dataset;

/// Sanitizes every string and object key; a string over `cap` chars is cut and gets `…`.
fn clean_value(value: &mut Value, cap: Option<usize>) {
    match value {
        Value::String(s) => {
            *s = crate::research::sanitize(s);
            if let Some(cap) = cap
                && let Some((end, _)) = s.char_indices().nth(cap)
            {
                s.truncate(end);
                s.push('…');
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| clean_value(v, cap)),
        Value::Object(map) => {
            *map = std::mem::take(map)
                .into_iter()
                .map(|(k, mut v)| {
                    clean_value(&mut v, cap);
                    (crate::research::sanitize(&k), v)
                })
                .collect();
        }
        _ => {}
    }
}

/// Strips control, bidi and zero-width characters from every page-derived string and object
/// key, for output to an agent or a terminal. Source URLs are already percent-encoded by the
/// URL parser.
pub fn sanitize(ds: &mut Dataset) {
    sanitize_capped(ds, None);
}

/// [`sanitize`], and cuts each string cell to `max_chars` characters (with a trailing `…`).
pub fn sanitize_capped(ds: &mut Dataset, max_chars: Option<usize>) {
    for row in &mut ds.rows {
        let mut values = Value::Object(std::mem::take(&mut row.values));
        clean_value(&mut values, max_chars);
        if let Value::Object(map) = values {
            row.values = map;
        }
        for c in &mut row.conflicts {
            *c = crate::research::sanitize(c);
        }
    }
}

/// A string cell starting with a formula or control character gets a leading `'`.
fn guard(s: &str) -> String {
    if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{s}")
    } else {
        s.to_owned()
    }
}

/// Strings are guarded; numbers stay as JSON text (`-2` is not a formula).
pub fn csv_cell(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => guard(s),
        Value::Number(_) | Value::Bool(_) | Value::Array(_) | Value::Object(_) => v.to_string(),
    }
}

pub fn write_csv(ds: &Dataset, with_sources: bool, w: &mut dyn Write) -> io::Result<()> {
    let mut out = csv::WriterBuilder::new()
        .terminator(csv::Terminator::Any(b'\n'))
        .from_writer(w);
    let mut header = Vec::new();
    for c in &ds.columns {
        header.push(guard(c));
        if with_sources {
            header.push(guard(&format!("{c}__source")));
        }
    }
    out.write_record(&header)?;
    for row in &ds.rows {
        let mut cells = Vec::new();
        for c in &ds.columns {
            cells.push(row.values.get(c).map(csv_cell).unwrap_or_default());
            if with_sources {
                cells.push(
                    row.sources
                        .get(c)
                        .map_or_else(String::new, |s| s.url.to_string()),
                );
            }
        }
        out.write_record(&cells)?;
    }
    out.flush()
}

#[allow(dead_code)] // Used by export unit tests.
pub fn write_json(ds: &Dataset, w: &mut dyn Write) -> io::Result<()> {
    serde_json::to_writer(w, ds).map_err(io::Error::from)
}

/// The dataset as JSON; without sources each row loses its `sources` object.
pub fn json_value(ds: &Dataset, with_sources: bool) -> Value {
    let mut value = serde_json::to_value(ds).unwrap_or(Value::Null);
    if !with_sources && let Some(rows) = value.get_mut("rows").and_then(Value::as_array_mut) {
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            row.remove("sources");
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::super::rows::{CellSource, Row};
    use super::*;
    use crate::structured::Layer;
    use serde_json::json;

    use url::Url;

    fn ds(rows: Vec<Vec<(&str, Value)>>) -> Dataset {
        let url = Url::parse("https://src.example/p").unwrap();
        Dataset {
            columns: vec!["name".into(), "note".into()],
            dropped_without_key: 2,
            rows: rows
                .into_iter()
                .map(|cells| Row {
                    key: String::new(),
                    sources: cells
                        .iter()
                        .map(|(k, _)| {
                            (
                                (*k).to_owned(),
                                CellSource {
                                    url: url.clone(),
                                    layer: Layer::JsonLd,
                                },
                            )
                        })
                        .collect(),
                    values: cells.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
                    conflicts: vec!["note".into()],
                })
                .collect(),
        }
    }

    #[test]
    fn sanitize_strips_hidden_characters_everywhere() {
        let mut d = ds(vec![vec![("name", json!("A\u{202e}B\u{200b}"))]]);
        d.rows[0].values.insert("tags".into(), json!(["x\u{7}y"]));
        d.rows[0].conflicts = vec!["na\u{202e}me".into()];
        sanitize(&mut d);
        assert_eq!(d.rows[0].values["name"], json!("AB"));
        assert_eq!(d.rows[0].values["tags"], json!(["xy"]));
        assert_eq!(d.rows[0].conflicts, ["name"]);
    }

    #[test]
    fn sanitize_cleans_object_keys_and_caps_cells() {
        let mut d = ds(vec![vec![("name", json!({"k\u{202e}ey": "v"}))]]);
        d.rows[0]
            .values
            .insert("note".into(), json!("\u{200b}=1+1 and a long tail"));
        sanitize_capped(&mut d, Some(5));
        assert_eq!(d.rows[0].values["name"], json!({"key": "v"}));
        assert_eq!(d.rows[0].values["note"], json!("=1+1 …"));
        // The formula guard runs on the sanitized text.
        assert_eq!(csv_cell(&d.rows[0].values["note"]), "'=1+1 …");
    }

    fn csv_of(ds: &Dataset, src: bool) -> String {
        let mut buf = Vec::new();
        write_csv(ds, src, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn formula_injection_neutralized() {
        assert_eq!(
            csv_cell(&json!("=HYPERLINK(\"http://evil\")")),
            "'=HYPERLINK(\"http://evil\")"
        );
        assert_eq!(csv_cell(&json!("-2+3")), "'-2+3");
        assert_eq!(csv_cell(&json!("+1")), "'+1");
        assert_eq!(csv_cell(&json!("@SUM(A1)")), "'@SUM(A1)");
        assert_eq!(csv_cell(&json!("\tx")), "'\tx");
        assert_eq!(csv_cell(&json!("\rx")), "'\rx");
        assert_eq!(csv_cell(&json!("safe=1")), "safe=1");
        // JSON numbers are not formulas
        assert_eq!(csv_cell(&json!(-2)), "-2");
        assert_eq!(csv_cell(&json!(-2.5)), "-2.5");
        assert_eq!(csv_cell(&json!(true)), "true");
        assert_eq!(csv_cell(&Value::Null), "");
    }

    #[test]
    fn quoting_and_newlines() {
        let d = ds(vec![vec![
            ("name", json!("Acme, \"Inc\"")),
            ("note", json!("a\nb")),
        ]]);
        assert_eq!(
            csv_of(&d, false),
            "name,note\n\"Acme, \"\"Inc\"\"\",\"a\nb\"\n"
        );
    }

    #[test]
    fn nested_values_are_json() {
        let d = ds(vec![vec![
            ("name", json!(["a", "b"])),
            ("note", json!({"k": 1})),
        ]]);
        assert_eq!(
            csv_of(&d, false),
            "name,note\n\"[\"\"a\"\",\"\"b\"\"]\",\"{\"\"k\"\":1}\"\n"
        );
    }

    #[test]
    fn sources_columns() {
        let d = ds(vec![vec![("name", json!("Acme"))]]);
        assert_eq!(
            csv_of(&d, true),
            "name,name__source,note,note__source\nAcme,https://src.example/p,,\n"
        );
    }

    #[test]
    fn json_round_trip_shape() {
        let d = ds(vec![vec![("name", json!("Acme")), ("note", json!(null))]]);
        let mut buf = Vec::new();
        write_json(&d, &mut buf).unwrap();
        let v: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(
            v,
            json!({
                "columns": ["name", "note"],
                "rows": [{
                    "values": {"name": "Acme", "note": null},
                    "sources": {
                        "name": {"url": "https://src.example/p", "layer": "json-ld"},
                        "note": {"url": "https://src.example/p", "layer": "json-ld"}
                    },
                    "conflicts": ["note"]
                }],
                "dropped_without_key": 2
            })
        );
    }
}
