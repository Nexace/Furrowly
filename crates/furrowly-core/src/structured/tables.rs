//! HTML table reader. All inputs are untrusted.

use super::{Layer, StructuredItem};
use scraper::{ElementRef, Html, Selector};
use serde_json::{Map, Value};

const MAX_TABLES: usize = 50;
const MAX_ROWS: usize = 1_000;
const MAX_CELL_CHARS: usize = 4_096;
const MAX_COLSPAN: usize = 64;
/// Columns a table is read with, and the characters of a column name: every row repeats the
/// names as keys, so unbounded headers multiply by the row count.
const MAX_COLUMNS: usize = 128;
const MAX_HEADER_CHARS: usize = 256;
/// Bytes of keys and values kept per table.
const MAX_TABLE_BYTES: usize = 8 * 1024 * 1024;

pub fn read_tables(html: &str) -> Vec<StructuredItem> {
    let doc = Html::parse_document(html);
    let table_sel = Selector::parse("table").expect("static selector");
    let row_sel = Selector::parse("tr").expect("static selector");
    let caption_sel = Selector::parse("caption").expect("static selector");
    let mut items = Vec::new();
    for table in doc.select(&table_sel) {
        if items.len() >= MAX_TABLES {
            break;
        }
        if inside_table(&table) {
            continue;
        }
        let rows: Vec<ElementRef> = table
            .select(&row_sel)
            .filter(|row| nearest_table_is(row, &table))
            .collect();
        if rows.len() < 2 {
            continue;
        }
        let mut props = Map::new();
        if let Some(caption) = table
            .select(&caption_sel)
            .find(|caption| nearest_table_is(caption, &table))
        {
            props.insert("caption".into(), Value::String(text(&caption)));
        }
        let head_rows: Vec<&ElementRef> = rows.iter().filter(|row| in_thead(row)).collect();
        let first = cells(&rows[0]);
        let key_value = head_rows.is_empty()
            && first.len() == 2
            && first[0].is_th
            && first.iter().any(|cell| !cell.is_th);
        if key_value {
            for row in &rows {
                if let [key, value, ..] = cells(row).as_slice() {
                    props.insert(key.text.clone(), Value::String(value.text.clone()));
                }
            }
        } else {
            let (header_cells, data_rows): (Vec<Cell>, Vec<&ElementRef>) = match head_rows.first() {
                Some(head) => (
                    cells(head),
                    rows.iter().filter(|row| !in_thead(row)).collect(),
                ),
                None => (first, rows[1..].iter().collect()),
            };
            let headers = expand(&header_cells);
            let mut total = 0usize;
            let mut records = Vec::new();
            for row in data_rows.into_iter().take(MAX_ROWS) {
                let record = record(&cells(row), &headers);
                total += record
                    .iter()
                    .map(|(k, v)| k.len() + v.as_str().map_or(0, str::len))
                    .sum::<usize>();
                if total > MAX_TABLE_BYTES {
                    break;
                }
                records.push(Value::Object(record));
            }
            props.insert("rows".into(), Value::Array(records));
        }
        items.push(StructuredItem {
            layer: Layer::Table,
            types: vec!["Table".into()],
            props,
        });
    }
    items
}

struct Cell {
    text: String,
    span: usize,
    is_th: bool,
}

fn cells(row: &ElementRef) -> Vec<Cell> {
    row.child_elements()
        .filter(|cell| matches!(cell.value().name(), "td" | "th"))
        .map(|cell| Cell {
            span: cell.value().attr("colspan").and_then(span).unwrap_or(1),
            is_th: cell.value().name() == "th",
            text: text(&cell),
        })
        .collect()
}

/// Colspan is capped so a hostile value cannot expand one cell into huge memory.
fn span(value: &str) -> Option<usize> {
    value
        .trim()
        .parse::<usize>()
        .ok()
        .map(|span| span.clamp(1, MAX_COLSPAN))
}

fn expand(cells: &[Cell]) -> Vec<String> {
    cells
        .iter()
        .flat_map(|cell| {
            let name: String = cell.text.chars().take(MAX_HEADER_CHARS).collect();
            std::iter::repeat_n(name, cell.span)
        })
        .take(MAX_COLUMNS)
        .collect()
}

fn record(cells: &[Cell], headers: &[String]) -> Map<String, Value> {
    let mut record = Map::new();
    let mut column = 0;
    'cells: for cell in cells {
        for _ in 0..cell.span {
            if column >= headers.len() {
                break 'cells;
            }
            let header = &headers[column];
            if !header.is_empty() {
                record.insert(header.clone(), Value::String(cell.text.clone()));
            }
            column += 1;
        }
    }
    record
}

fn text(el: &ElementRef) -> String {
    let joined: String = el.text().collect();
    let mut text = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > MAX_CELL_CHARS {
        text = text.chars().take(MAX_CELL_CHARS).collect();
    }
    text
}

fn nearest_table_is(el: &ElementRef, table: &ElementRef) -> bool {
    let mut node = el.parent();
    while let Some(current) = node {
        if let Some(element) = current.value().as_element()
            && element.name() == "table"
        {
            return current.id() == table.id();
        }
        node = current.parent();
    }
    false
}

fn inside_table(el: &ElementRef) -> bool {
    let mut node = el.parent();
    while let Some(current) = node {
        if current
            .value()
            .as_element()
            .is_some_and(|element| element.name() == "table")
        {
            return true;
        }
        node = current.parent();
    }
    false
}

fn in_thead(row: &ElementRef) -> bool {
    let mut node = row.parent();
    while let Some(current) = node {
        if let Some(element) = current.value().as_element() {
            match element.name() {
                "thead" => return true,
                "table" => return false,
                _ => {}
            }
        }
        node = current.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structured::Layer;
    use serde_json::Value;

    fn fx(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/structured/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn item<'a>(items: &'a [StructuredItem], caption: &str) -> &'a StructuredItem {
        items
            .iter()
            .find(|item| item.props.get("caption").and_then(Value::as_str) == Some(caption))
            .unwrap_or_else(|| panic!("no table captioned {caption}"))
    }

    #[test]
    fn header_row_tables_become_records() {
        let items = read_tables(&fx("tables.html"));
        let prices = item(&items, "Prices");
        assert_eq!(prices.layer, Layer::Table);
        assert_eq!(prices.types, ["Table"]);
        let rows = prices.props["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["Name"], "Widget");
        assert_eq!(rows[1]["Price"], "$12");
    }

    #[test]
    fn key_value_tables_become_props() {
        let items = read_tables(&fx("tables.html"));
        let specs = item(&items, "Specs");
        assert_eq!(specs.props["Weight"], "2 kg");
        assert_eq!(specs.props["Color"], "Red");
        assert!(specs.props.get("rows").is_none());
    }

    #[test]
    fn colspan_and_missing_cells() {
        let items = read_tables(&fx("tables.html"));
        let sizes = item(&items, "Sizes");
        let rows = sizes.props["rows"].as_array().unwrap();
        assert_eq!(rows[0]["Size"], "Large");
        assert_eq!(rows[0]["EU"], "Large");
        assert_eq!(rows[0]["US"], "12");
        assert_eq!(rows[1]["Size"], "Small");
        assert!(rows[1].get("EU").is_none());
        assert!(rows[1].get("US").is_none());
    }

    #[test]
    fn layout_tables_with_one_row_skipped() {
        let items = read_tables(&fx("tables.html"));
        assert_eq!(items.len(), 4);
        assert!(
            items
                .iter()
                .all(|item| item.props.get("caption").and_then(Value::as_str) != Some("Layout"))
        );
    }

    #[test]
    fn nested_tables_skipped() {
        let items = read_tables(&fx("tables.html"));
        assert!(
            items
                .iter()
                .all(|item| item.props.get("caption").and_then(Value::as_str) != Some("Nested"))
        );
        assert!(items.iter().all(|item| {
            item.props
                .get("rows")
                .and_then(Value::as_array)
                .is_none_or(|rows| rows.iter().all(|row| row.get("X").is_none()))
        }));
    }

    #[test]
    fn caps_rows() {
        let mut html = String::from("<table><tr><th>N</th></tr>");
        for i in 0..1_500 {
            html.push_str(&format!("<tr><td>{i}</td></tr>"));
        }
        html.push_str("</table>");
        let items = read_tables(&html);
        let rows = items[0].props["rows"].as_array().unwrap();
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(rows[MAX_ROWS - 1]["N"], "999");
    }

    #[test]
    fn caps_tables() {
        let table = "<table><tr><th>A</th></tr><tr><td>1</td></tr></table>";
        assert_eq!(read_tables(&table.repeat(60)).len(), MAX_TABLES);
    }

    #[test]
    fn caps_cell_text() {
        let long = "x".repeat(MAX_CELL_CHARS + 100);
        let html = format!("<table><tr><th>A</th></tr><tr><td>{long}</td></tr></table>");
        let items = read_tables(&html);
        assert_eq!(
            items[0].props["rows"][0]["A"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            MAX_CELL_CHARS
        );
    }

    #[test]
    fn colspan_bomb_is_capped() {
        let mut html =
            String::from(r#"<table><tr><th colspan="1000000">A</th><th>B</th></tr><tr>"#);
        for _ in 0..MAX_COLSPAN {
            html.push_str("<td>x</td>");
        }
        html.push_str("<td>y</td></tr></table>");
        let items = read_tables(&html);
        assert_eq!(items.len(), 1);
        // The capped span puts header B at column 64, where the last cell lands.
        assert_eq!(items[0].props["rows"][0]["B"], "y");
        assert!(serde_json::to_string(&items).unwrap().len() < 10_000);
    }

    #[test]
    fn malformed_tables_do_not_panic() {
        let html = "<table><tr><th>A<th>B<tr><td>1<td>2<table><tr><td>x";
        assert!(read_tables(html).len() <= 1);
        assert!(read_tables("<table><tr><td>unclosed").is_empty());
    }

    #[test]
    fn a_hostile_table_cannot_multiply_its_headers_by_its_rows() {
        let head: String = (0..256)
            .map(|i| format!("<th>{i}{}</th>", "h".repeat(4_000)))
            .collect();
        let row = format!("<tr>{}</tr>", "<td colspan=64>x</td>".repeat(4));
        let html = format!("<table><tr>{head}</tr>{}</table>", row.repeat(MAX_ROWS));
        let items = read_tables(&html);
        let size = serde_json::to_string(&items.iter().map(|i| &i.props).collect::<Vec<_>>())
            .unwrap()
            .len();
        assert!(size < 2 * MAX_TABLE_BYTES, "{size} bytes from a ~1 MB page");
    }
}
