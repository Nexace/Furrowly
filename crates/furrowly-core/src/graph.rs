//! Link graph: outbound links per stored document, backlinks and co-citation.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::links::{OutLink, outbound_links};
use crate::store::{Store, StoreError};
use crate::urlnorm::Url;

/// A link to or from a page. `title` is set when that page is indexed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkRef {
    pub url: Url,
    pub title: Option<String>,
    pub anchor: String,
}

/// A page cited together with the queried page by `shared_citers` indexed pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoCited {
    pub url: Url,
    pub title: Option<String>,
    pub shared_citers: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Related {
    pub url: Url,
    pub indexed: bool,
    pub outbound: Vec<LinkRef>,
    pub inbound: Vec<LinkRef>,
    pub cocited: Vec<CoCited>,
}

/// Swaps the links of one document inside the caller's transaction.
pub(crate) fn replace_links_in(
    conn: &Connection,
    doc_id: i64,
    links: &[OutLink],
) -> Result<(), StoreError> {
    conn.execute("DELETE FROM links WHERE src_doc_id = ?1", [doc_id])?;
    let mut insert = conn.prepare_cached(
        "INSERT OR IGNORE INTO links (src_doc_id, dst_url, anchor) VALUES (?1, ?2, ?3)",
    )?;
    for link in links {
        insert.execute(params![doc_id, link.url.as_str(), link.anchor])?;
    }
    Ok(())
}

fn url_col(row: &rusqlite::Row, idx: usize) -> rusqlite::Result<Url> {
    let text: String = row.get(idx)?;
    Url::parse(&text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))
    })
}

impl Store {
    /// Replaces the outbound links of `doc_id` in one transaction.
    pub fn replace_links(&mut self, doc_id: i64, links: &[OutLink]) -> Result<(), StoreError> {
        let tx = self.conn_mut().transaction()?;
        replace_links_in(&tx, doc_id, links)?;
        tx.commit()?;
        Ok(())
    }

    /// Outbound links, backlinks and co-cited pages of `url` (canonical), each capped at `limit`.
    /// An unknown URL gives empty lists, not an error.
    pub fn related(&self, url: &Url, limit: usize) -> Result<Related, StoreError> {
        self.related_visible(url, limit, &|_| false)
    }

    /// [`Store::related`] for a caller that may not see pages for which `hidden` is true: no
    /// list names such a page, the cap applies after they are dropped, and a co-citation counts
    /// only citing pages the caller may see (a page cited together with `url` only by hidden
    /// pages is not listed), so nothing in the answer comes from a hidden page's links.
    pub fn related_visible(
        &self,
        url: &Url,
        limit: usize,
        hidden: &dyn Fn(&Url) -> bool,
    ) -> Result<Related, StoreError> {
        let conn = self.conn();
        let doc_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM documents WHERE url = ?1",
                [url.as_str()],
                |r| r.get(0),
            )
            .ok();
        let link_refs =
            |sql: &str, key: rusqlite::types::Value| -> Result<Vec<LinkRef>, StoreError> {
                let mut stmt = conn.prepare(sql)?;
                let rows = stmt.query_map(params![key], |r| {
                    Ok(LinkRef {
                        url: url_col(r, 0)?,
                        title: r.get(1)?,
                        anchor: r.get(2)?,
                    })
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let row = row?;
                    if out.len() >= limit {
                        break;
                    }
                    if !hidden(&row.url) {
                        out.push(row);
                    }
                }
                Ok(out)
            };
        let outbound = match doc_id {
            Some(id) => link_refs(
                "SELECT l.dst_url, d.title, l.anchor FROM links l
                 LEFT JOIN documents d ON d.url = l.dst_url
                 WHERE l.src_doc_id = ?1 ORDER BY l.dst_url",
                id.into(),
            )?,
            None => Vec::new(),
        };
        let inbound = link_refs(
            "SELECT s.url, s.title, l.anchor FROM links l JOIN documents s ON s.id = l.src_doc_id
             WHERE l.dst_url = ?1 ORDER BY s.url",
            url.as_str().to_owned().into(),
        )?;
        // Co-citation, counted here so that hidden citing pages count for nothing.
        let mut citers = conn.prepare(
            "SELECT DISTINCT s.id, s.url FROM links l JOIN documents s ON s.id = l.src_doc_id
             WHERE l.dst_url = ?1",
        )?;
        let visible: Vec<i64> = citers
            .query_map([url.as_str()], |r| Ok((r.get::<_, i64>(0)?, url_col(r, 1))))?
            .filter_map(|row| match row {
                Ok((id, Ok(citer))) if !hidden(&citer) => Some(Ok(id)),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            .collect::<Result<_, _>>()?;
        let mut counts: std::collections::BTreeMap<String, u32> = Default::default();
        let mut targets = conn.prepare(
            "SELECT DISTINCT dst_url FROM links WHERE src_doc_id = ?1 AND dst_url != ?2",
        )?;
        for id in visible {
            for dst in targets.query_map(params![id, url.as_str()], |r| r.get::<_, String>(0))? {
                *counts.entry(dst?).or_default() += 1;
            }
        }
        let mut ranked: Vec<(String, u32)> = counts.into_iter().filter(|(_, c)| *c >= 2).collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut title = conn.prepare("SELECT title FROM documents WHERE url = ?1")?;
        let mut cocited = Vec::new();
        for (dst, shared_citers) in ranked {
            if cocited.len() >= limit {
                break;
            }
            let Ok(dst_url) = Url::parse(&dst) else {
                continue;
            };
            if hidden(&dst_url) {
                continue;
            }
            let title: Option<String> = title
                .query_row([dst.as_str()], |r| r.get(0))
                .optional()?
                .flatten();
            cocited.push(CoCited {
                url: dst_url,
                title,
                shared_citers,
            });
        }
        Ok(Related {
            url: url.clone(),
            indexed: doc_id.is_some(),
            outbound,
            inbound,
            cocited,
        })
    }

    /// Re-parses every stored document's Markdown (its URL as base) and rewrites the whole
    /// link table. Returns the links written.
    pub fn rebuild_links(&mut self) -> Result<u64, StoreError> {
        let tx = self.conn_mut().transaction()?;
        let written = rebuild_links_in(&tx)?;
        tx.commit()?;
        Ok(written)
    }
}

/// Rewrites the whole link table inside the caller's transaction, one document at a time so
/// the corpus is never held in memory. Documents whose URL does not parse or whose text is
/// not valid UTF-8 are skipped. Returns the links written.
pub(crate) fn rebuild_links_in(conn: &Connection) -> Result<u64, StoreError> {
    rebuild_links_progress(conn, &mut |_, _| {})
}

/// As [`rebuild_links_in`], calling `progress(done, total)` before each document.
pub(crate) fn rebuild_links_progress(
    conn: &Connection,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<u64, StoreError> {
    conn.execute("DELETE FROM links", [])?;
    let ids = {
        let mut stmt = conn.prepare("SELECT id FROM documents ORDER BY id")?;
        stmt.query_map([], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut doc = conn.prepare("SELECT url, markdown FROM documents WHERE id = ?1")?;
    let mut written = 0u64;
    let total = ids.len();
    for (done, id) in ids.into_iter().enumerate() {
        progress(done, total);
        let row = doc.query_row([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        });
        let (url, markdown) = match row {
            Ok(row) => row,
            Err(
                rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::Utf8Error(..)
                | rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::QueryReturnedNoRows,
            ) => continue,
            Err(e) => return Err(e.into()),
        };
        // A stored URL that no longer parses has no base to resolve against.
        let Ok(base) = Url::parse(&url) else { continue };
        let links = outbound_links(&markdown, &base);
        replace_links_in(conn, id, &links)?;
        written += links.len() as u64;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;
    use crate::chunk::chunk;
    use crate::schema;
    use crate::store::{DocSource, NewDocument};

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        (dir, store)
    }

    fn put(store: &mut Store, u: &str, markdown: &str) -> i64 {
        store
            .upsert(&NewDocument {
                url: url(u),
                title: format!("T {u}"),
                markdown: markdown.into(),
                text: markdown.into(),
                passages: chunk(markdown),
                fetched_at: 1,
                source: DocSource::AgentFetch,
            })
            .unwrap()
    }

    fn link_count(store: &Store) -> i64 {
        store
            .conn()
            .query_row("SELECT COUNT(*) FROM links", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn outbound_and_inbound_roundtrip() {
        let (_d, mut store) = open();
        put(
            &mut store,
            "https://a.test/",
            "see [B page](https://b.test/)",
        );
        put(&mut store, "https://b.test/", "plain");

        let a = store.related(&url("https://a.test/"), 10).unwrap();
        assert!(a.indexed);
        assert_eq!(
            a.outbound,
            vec![LinkRef {
                url: url("https://b.test/"),
                title: Some("T https://b.test/".into()),
                anchor: "B page".into()
            }]
        );
        let b = store.related(&url("https://b.test/"), 10).unwrap();
        assert_eq!(b.inbound.len(), 1);
        assert_eq!(b.inbound[0].url, url("https://a.test/"));
        assert_eq!(b.inbound[0].anchor, "B page");
        assert!(b.outbound.is_empty());
    }

    #[test]
    fn cocitation_requires_two_shared_citers() {
        let (_d, mut store) = open();
        put(
            &mut store,
            "https://p1.test/",
            "[x](https://x.test/) [y](https://y.test/) [z](https://z.test/)",
        );
        put(
            &mut store,
            "https://p2.test/",
            "[x](https://x.test/) [y](https://y.test/)",
        );

        let r = store.related(&url("https://x.test/"), 10).unwrap();
        assert!(!r.indexed);
        assert_eq!(r.inbound.len(), 2);
        // y is cited with x by two pages; z by only one.
        assert_eq!(
            r.cocited,
            vec![CoCited {
                url: url("https://y.test/"),
                title: None,
                shared_citers: 2
            }]
        );
    }

    #[test]
    fn deleting_document_cascades_links() {
        let (_d, mut store) = open();
        let id = put(&mut store, "https://a.test/", "[b](https://b.test/)");
        assert_eq!(link_count(&store), 1);
        store.delete_doc(id).unwrap();
        assert_eq!(link_count(&store), 0);
    }

    #[test]
    fn eviction_cascades_links() {
        let (_d, mut store) = open();
        put(&mut store, "https://a.test/", "[b](https://b.test/)");
        assert_eq!(link_count(&store), 1);
        let report = store.enforce_budget(1).unwrap();
        assert_eq!(report.evicted, 1);
        assert_eq!(link_count(&store), 0);
    }

    #[test]
    fn replace_links_swaps_and_changed_content_rewrites() {
        let (_d, mut store) = open();
        let id = put(&mut store, "https://a.test/", "[b](https://b.test/)");
        store
            .replace_links(
                id,
                &[OutLink {
                    url: url("https://c.test/"),
                    anchor: "c".into(),
                }],
            )
            .unwrap();
        assert_eq!(
            store.related(&url("https://a.test/"), 10).unwrap().outbound[0].url,
            url("https://c.test/")
        );
        put(&mut store, "https://a.test/", "[d](https://d.test/)");
        assert_eq!(
            store.related(&url("https://a.test/"), 10).unwrap().outbound[0].url,
            url("https://d.test/")
        );
        assert_eq!(link_count(&store), 1);
    }

    #[test]
    fn rebuild_from_stored_markdown() {
        let (_d, mut store) = open();
        put(
            &mut store,
            "https://a.test/",
            "[b](/rel) [c](https://c.test/)",
        );
        store.conn().execute("DELETE FROM links", []).unwrap();
        assert_eq!(store.rebuild_links().unwrap(), 2);
        let a = store.related(&url("https://a.test/"), 10).unwrap();
        let dsts: Vec<_> = a
            .outbound
            .iter()
            .map(|l| l.url.as_str().to_owned())
            .collect();
        assert_eq!(dsts, ["https://a.test/rel", "https://c.test/"]);
    }

    #[test]
    fn migration_keeps_existing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let conn = Connection::open(&path).unwrap();
        for sql in [schema::V1, schema::V2, schema::V4, schema::V5, schema::V6] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 6;").unwrap();
        conn.execute(
            "INSERT INTO documents (url, title, markdown, content_hash, source, fetched_at,
                                    last_accessed, host)
             VALUES ('https://a.test/', 'T', '[b](/b) and [c](https://c.test/)', 'h',
                     'agent_fetch', 1, 1, 'a.test'),
                    ('not a url', 'Bad', '[x](https://x.test/)', 'h2', 'agent_fetch', 1, 1, NULL),
                    ('https://e.test/', 'E', CAST(X'FF' AS TEXT), 'h3', 'agent_fetch', 1, 1,
                     'e.test')",
            [],
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();

        let v: i64 = store
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 10);
        let docs: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs, 3);
        // Backfilled from the stored Markdown; the unparsable URL and the non-UTF-8 document
        // are skipped without failing the migration.
        assert_eq!(link_count(&store), 2);
        let dsts: Vec<_> = store
            .related(&url("https://a.test/"), 10)
            .unwrap()
            .outbound
            .into_iter()
            .map(|l| l.url.as_str().to_owned())
            .collect();
        assert_eq!(dsts, ["https://a.test/b", "https://c.test/"]);
    }

    #[test]
    fn related_unknown_url_is_empty_not_error() {
        let (_d, store) = open();
        let r = store.related(&url("https://nowhere.test/"), 10).unwrap();
        assert!(!r.indexed);
        assert!(r.outbound.is_empty() && r.inbound.is_empty() && r.cocited.is_empty());
    }
}
