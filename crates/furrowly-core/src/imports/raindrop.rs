//! Raindrop.io CSV export.

use super::{ImportError, ImportItem, ImportKind, MAX_IMPORT_ITEMS, column, split_tags, text_at};

/// Columns by header name; only `url` is required. `tags` are comma-separated,
/// `created` is ISO 8601, `folder` is appended as a tag.
pub fn parse_raindrop_csv(bytes: &[u8]) -> Result<Vec<ImportItem>, ImportError> {
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(bytes);
    let headers = reader
        .headers()
        .map_err(|e| ImportError::Parse(e.to_string()))?
        .clone();
    let url = column(&headers, "url")
        .ok_or_else(|| ImportError::Parse("missing url column".to_owned()))?;
    let title = column(&headers, "title");
    let tags_idx = column(&headers, "tags");
    let created = column(&headers, "created");
    let folder = column(&headers, "folder");

    Ok(reader
        .records()
        .filter_map(Result::ok)
        .filter_map(|rec| {
            let url = text_at(&rec, Some(url))?;
            let mut tags = tags_idx
                .and_then(|i| rec.get(i))
                .map(|t| split_tags(t, ','))
                .unwrap_or_default();
            if let Some(folder) = text_at(&rec, folder) {
                tags.push(folder);
            }
            Some(ImportItem {
                url,
                title: text_at(&rec, title),
                tags,
                added_at: created
                    .and_then(|i| rec.get(i))
                    .and_then(|t| crate::feeds::parse_timestamp(t.trim())),
                kind: ImportKind::Bookmark,
            })
        })
        .take(MAX_IMPORT_ITEMS)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/fixtures/imports/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn raindrop_csv_by_header() {
        let items = parse_raindrop_csv(&fixture("raindrop.csv")).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].url, "https://rain.example.com/1");
        assert_eq!(items[0].title.as_deref(), Some("Rain one"));
        assert_eq!(items[0].tags, ["rust", "cli", "Dev"]);
        assert_eq!(items[0].added_at, Some(1714557600));
        assert_eq!(items[1].tags, ["Reading"]);
        assert_eq!(items[1].added_at, Some(1714608000));
        assert!(items.iter().all(|i| matches!(i.kind, ImportKind::Bookmark)));
    }
}
