//! CSV and JSON export. Cell text is page-derived, so CSV cells are guarded against
//! spreadsheet formula injection.

use std::io::{self, Write};

use serde_json::Value;

use super::rows::Dataset;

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

pub fn write_json(ds: &Dataset, w: &mut dyn Write) -> io::Result<()> {
    serde_json::to_writer(w, ds).map_err(io::Error::from)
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
