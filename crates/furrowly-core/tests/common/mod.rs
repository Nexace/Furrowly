//! Helpers shared by the doctor, backup and durability tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::{Url, content_hash};
use rusqlite::Connection;

pub fn doc(url: &str, text: &str) -> NewDocument {
    NewDocument {
        url: Url::parse(url).unwrap(),
        title: format!("title of {url}"),
        markdown: format!("# {url}\n\n{text}"),
        text: text.to_owned(),
        passages: vec![text.to_owned(), format!("{text} second passage")],
        fetched_at: 1_700_000_000,
        source: DocSource::AgentFetch,
    }
}

/// An index with `docs` documents, closed again (so no WAL is left behind).
pub fn index_with(dir: &Path, name: &str, docs: usize) -> PathBuf {
    let path = dir.join(name);
    let mut store = Store::open(&path).unwrap();
    for i in 0..docs {
        store
            .upsert(&doc(
                &format!("https://docs.synth.test/{name}/{i}"),
                &format!("synthetic text number {i} about bread"),
            ))
            .unwrap();
    }
    path
}

/// The documents' `(url, content_hash)` pairs in id order, read straight from the file.
pub fn stored(path: &Path) -> Vec<(String, String)> {
    let conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut stmt = conn
        .prepare("SELECT url, content_hash FROM documents ORDER BY id")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

pub fn hash_of(text: &str) -> String {
    content_hash(text)
}
