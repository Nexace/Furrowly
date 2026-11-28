//! Pocket CSV export.

use super::{ImportError, ImportItem, ImportKind, MAX_IMPORT_ITEMS, column, split_tags, text_at};

/// Columns by header name (`title,url,time_added,tags,status`), tags `|`-separated,
/// status appended as a tag. Only `url` is required.
pub fn parse_pocket_csv(bytes: &[u8]) -> Result<Vec<ImportItem>, ImportError> {
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(bytes);
    let headers = reader
        .headers()
        .map_err(|e| ImportError::Parse(e.to_string()))?
        .clone();
    let url = column(&headers, "url")
        .ok_or_else(|| ImportError::Parse("missing url column".to_owned()))?;
    let title = column(&headers, "title");
    let time_added = column(&headers, "time_added");
    let tags_idx = column(&headers, "tags");
    let status = column(&headers, "status");

    Ok(reader
        .records()
        .filter_map(Result::ok)
        .filter_map(|rec| {
            let url = text_at(&rec, Some(url))?;
            let mut tags = tags_idx
                .and_then(|i| rec.get(i))
                .map(|t| split_tags(t, '|'))
                .unwrap_or_default();
            if let Some(status) = text_at(&rec, status) {
                tags.push(status);
            }
            Some(ImportItem {
                url,
                title: text_at(&rec, title),
                tags,
                added_at: time_added
                    .and_then(|i| rec.get(i))
                    .and_then(|t| t.trim().parse().ok()),
                kind: ImportKind::Bookmark,
            })
        })
        .take(MAX_IMPORT_ITEMS)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imports::{netscape, raindrop};

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/fixtures/imports/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn urls(items: &[ImportItem]) -> Vec<&str> {
        items.iter().map(|i| i.url.as_str()).collect()
    }

    #[test]
    fn pocket_html_and_csv() {
        let html_text = String::from_utf8(fixture("pocket_ril_export.html")).unwrap();
        let html = netscape::parse_netscape_html(&html_text);
        let csv = parse_pocket_csv(&fixture("pocket.csv")).unwrap();

        assert_eq!(urls(&html), urls(&csv));
        assert_eq!(html.len(), 3);
        assert_eq!(html[0].tags, ["a", "b"]);
        assert!(html[1].tags.is_empty());
        assert!(!html.iter().any(|i| i.tags.iter().any(|t| t == "unread")));
        assert_eq!(csv[0].tags, ["a", "b", "unread"]);
        assert_eq!(csv[1].tags, ["unread"]);
        assert_eq!(html[0].added_at, Some(1714557600));
        assert_eq!(csv[0].added_at, Some(1714557600));
        assert!(
            html.iter()
                .chain(&csv)
                .all(|i| matches!(i.kind, ImportKind::Bookmark))
        );
    }

    #[test]
    fn csv_rows_without_url_skipped() {
        let items = parse_pocket_csv(b"title,url\nnone,\nbroken\nok,https://e.com/ok\n").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, "https://e.com/ok");
    }

    #[test]
    fn csv_missing_url_column_is_error() {
        assert!(matches!(
            parse_pocket_csv(b"title,tags\nx,a|b\n"),
            Err(ImportError::Parse(_))
        ));
        assert!(matches!(
            raindrop::parse_raindrop_csv(b"title,folder\nx,Dev\n"),
            Err(ImportError::Parse(_))
        ));
    }
}
