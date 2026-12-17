//! Netscape bookmark HTML (browsers, Pocket and Raindrop HTML exports).

use std::sync::LazyLock;

use scraper::{Html, Selector};

use super::{ImportItem, ImportKind, MAX_IMPORT_ITEMS, split_tags};

static LINK: LazyLock<Option<Selector>> = LazyLock::new(|| Selector::parse("a[href]").ok());

/// Every `a[href]` in document order. Title comes from link text, dates from
/// `add_date` (browsers) or `time_added` (Pocket), tags from `tags`.
pub fn parse_netscape_html(html: &str) -> Vec<ImportItem> {
    let Some(selector) = LINK.as_ref() else {
        return Vec::new();
    };
    let doc = Html::parse_document(html);
    doc.select(selector)
        .take(MAX_IMPORT_ITEMS)
        .filter_map(|a| {
            let url = a.value().attr("href")?.trim();
            if url.is_empty() {
                return None;
            }
            let title = a.text().collect::<String>();
            let title = title.trim();
            let added_at = ["add_date", "time_added"]
                .iter()
                .find_map(|name| a.value().attr(name)?.trim().parse::<i64>().ok());
            let tags = a
                .value()
                .attr("tags")
                .map(|t| split_tags(t, ','))
                .unwrap_or_default();
            Some(ImportItem {
                url: url.to_owned(),
                title: (!title.is_empty()).then(|| title.to_owned()),
                tags,
                added_at,
                kind: ImportKind::Bookmark,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/imports/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn netscape_nested_folders() {
        let items = parse_netscape_html(&fixture("bookmarks.html"));
        assert_eq!(items.len(), 4);
        let urls: Vec<_> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://a.example.com/one",
                "https://b.example.com/two",
                "https://c.example.com/three",
                "https://d.example.com/four"
            ]
        );
        assert_eq!(items[0].added_at, Some(1714557600));
        assert_eq!(items[1].tags, ["rust", "tools"]);
        assert_eq!(items[3].added_at, None);
        assert!(items.iter().all(|i| matches!(i.kind, ImportKind::Bookmark)));

        let malformed = parse_netscape_html("<a href=");
        assert!(malformed.iter().all(|i| !i.url.is_empty()));
    }
}
