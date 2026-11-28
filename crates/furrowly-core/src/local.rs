//! Local BM25 search over the document store.

use std::collections::HashSet;

use crate::store::{Store, StoreError};
use crate::urlnorm::Url;

/// A matching document, one hit per document.
#[derive(Debug)]
pub struct LocalHit {
    pub url: Url,
    pub title: String,
    pub snippet: String,
    pub fetched_at: i64,
    pub score: f64,
}

/// A matching passage, largest score first.
#[derive(Debug, serde::Serialize)]
pub struct PassageHit {
    pub url: Url,
    pub title: String,
    pub text: String,
    pub fetched_at: i64,
    pub est_tokens: usize,
}

/// Build an FTS5 query from user text: every token with a letter or digit
/// becomes a quoted phrase, joined by implicit AND. `None` when nothing
/// searchable remains.
pub fn fts_query(user: &str) -> Option<String> {
    let terms = terms(user);
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

/// Rough token count for a passage.
pub fn est_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// Search documents by BM25 (title weighted 5x), best match first. Each
/// returned document gets a snippet from its best-matching passage and its
/// `last_accessed` refreshed.
pub fn search_docs(store: &Store, query: &str, limit: usize) -> Result<Vec<LocalHit>, StoreError> {
    search_docs_with(store, query, limit, &|_| false, true)
}

/// Like [`search_docs`], but hosts for which `blocked` is true are skipped before they count
/// toward `limit` and are never touched. `count_access` false refreshes `last_accessed` only
/// (the `ranking.personalize = false` privacy setting).
pub fn search_docs_with(
    store: &Store,
    query: &str,
    limit: usize,
    blocked: &dyn Fn(&str) -> bool,
    count_access: bool,
) -> Result<Vec<LocalHit>, StoreError> {
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for row in ranked_hits(store, &terms(query), None)? {
        if hits.len() >= limit {
            break;
        }
        let url = Url::parse(&row.url)?;
        if url.host_str().is_some_and(blocked) || !seen.insert(row.doc_id) {
            continue;
        }
        ids.push(row.doc_id);
        hits.push(LocalHit {
            url,
            title: row.title,
            snippet: snippet(&row.text),
            fetched_at: row.fetched_at,
            score: row.score,
        });
    }
    touch(store, &ids, count_access);
    Ok(hits)
}

/// Best-effort: a failed recency update must not fail the search.
fn touch(store: &Store, ids: &[i64], count_access: bool) {
    if count_access {
        let _ = store.touch_many(ids);
        return;
    }
    for chunk in ids.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let args = std::iter::once(crate::store::now()).chain(chunk.iter().copied());
        let _ = store.conn().execute(
            &format!("UPDATE documents SET last_accessed = ?1 WHERE id IN ({marks})"),
            rusqlite::params_from_iter(args),
        );
    }
}

/// Distinct documents matching `query` (same AND-then-OR fallback as the search).
pub fn count_matches(store: &Store, query: &str) -> Result<u64, StoreError> {
    let terms = terms(query);
    if terms.is_empty() {
        return Ok(0);
    }
    let count = |fts: &str| -> Result<u64, StoreError> {
        let n: i64 = store.conn().query_row(
            "SELECT count(DISTINCT p.doc_id) FROM passages_fts
             JOIN passages p ON p.id = passages_fts.rowid
             WHERE passages_fts MATCH ?1",
            [fts],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(n).unwrap_or(0))
    };
    let all = count(&terms.join(" "))?;
    if all == 0 && terms.len() > 1 {
        return count(&terms.join(" OR "));
    }
    Ok(all)
}

/// Search passages by BM25 (title weighted 5x), taking hits in rank order
/// while the token budget and passage count allow. Skipped candidates do not
/// stop the scan: a later, smaller passage can still fit.
pub fn search_passages(
    store: &Store,
    query: &str,
    token_budget: usize,
    max_passages: usize,
) -> Result<Vec<PassageHit>, StoreError> {
    search_passages_with(store, query, token_budget, max_passages, &|_| false, true)
}

/// Like [`search_passages`], skipping hosts for which `blocked` is true; see [`search_docs_with`].
pub fn search_passages_with(
    store: &Store,
    query: &str,
    token_budget: usize,
    max_passages: usize,
    blocked: &dyn Fn(&str) -> bool,
    count_access: bool,
) -> Result<Vec<PassageHit>, StoreError> {
    passage_hits(
        store,
        query,
        token_budget,
        max_passages,
        blocked,
        count_access,
        None,
    )
}

/// Like [`search_passages`], but only over the documents linked to `package_id`.
pub fn search_package_passages(
    store: &Store,
    package_id: i64,
    query: &str,
    token_budget: usize,
    max_passages: usize,
) -> Result<Vec<PassageHit>, StoreError> {
    passage_hits(
        store,
        query,
        token_budget,
        max_passages,
        &|_| false,
        true,
        Some(package_id),
    )
}

/// Shared passage search: rank order, budget and count caps, and an optional package filter.
fn passage_hits(
    store: &Store,
    query: &str,
    token_budget: usize,
    max_passages: usize,
    blocked: &dyn Fn(&str) -> bool,
    count_access: bool,
    package_id: Option<i64>,
) -> Result<Vec<PassageHit>, StoreError> {
    let mut hits = Vec::new();
    let mut remaining = token_budget;
    let mut touched = HashSet::new();
    for row in ranked_hits(store, &terms(query), package_id)? {
        if hits.len() >= max_passages {
            break;
        }
        let url = Url::parse(&row.url)?;
        if url.host_str().is_some_and(blocked) {
            continue;
        }
        let tokens = est_tokens(&row.text);
        if tokens > remaining {
            continue;
        }
        remaining -= tokens;
        touched.insert(row.doc_id);
        hits.push(PassageHit {
            url,
            title: row.title,
            text: row.text,
            fetched_at: row.fetched_at,
            est_tokens: tokens,
        });
    }
    touch(
        store,
        &touched.into_iter().collect::<Vec<_>>(),
        count_access,
    );
    Ok(hits)
}

struct Ranked {
    doc_id: i64,
    url: String,
    title: String,
    fetched_at: i64,
    text: String,
    score: f64,
}

/// Quoted phrases for every token that has a letter or digit, with inner `"`
/// doubled so FTS5 cannot read user text as syntax.
fn terms(user: &str) -> Vec<String> {
    user.split_whitespace()
        .filter(|token| token.chars().any(char::is_alphanumeric))
        .map(crate::cjk::fts_term)
        .collect()
}

/// Run the AND query; when it matches nothing, retry any term (OR).
fn ranked_hits(
    store: &Store,
    terms: &[String],
    package_id: Option<i64>,
) -> Result<Vec<Ranked>, StoreError> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let rows = ranked(store, &terms.join(" "), package_id)?;
    if rows.is_empty() && terms.len() > 1 {
        return ranked(store, &terms.join(" OR "), package_id);
    }
    Ok(rows)
}

fn ranked(store: &Store, fts: &str, package_id: Option<i64>) -> Result<Vec<Ranked>, StoreError> {
    let mut stmt = store.conn().prepare(
        "SELECT p.doc_id, d.url, d.title, d.fetched_at, p.text,
                bm25(passages_fts, 5.0, 1.0) AS rank
         FROM passages_fts
         JOIN passages p ON p.id = passages_fts.rowid
         JOIN documents d ON d.id = p.doc_id
         WHERE passages_fts MATCH ?1
           AND (?2 IS NULL OR p.doc_id IN
                (SELECT doc_id FROM package_docs WHERE package_id = ?2))
         ORDER BY rank",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![fts, package_id], |row| {
            Ok(Ranked {
                doc_id: row.get(0)?,
                url: row.get(1)?,
                title: row.get(2)?,
                fetched_at: row.get(3)?,
                text: row.get(4)?,
                // bm25 is more negative for better matches.
                score: -row.get::<_, f64>(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The snippet is the best passage's text, capped at 300 characters.
fn snippet(text: &str) -> String {
    text.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use crate::store::{DocSource, NewDocument};

    fn add_doc<S: AsRef<str>>(
        store: &mut Store,
        url: &str,
        title: &str,
        passages: &[S],
        fetched_at: i64,
    ) {
        let text = passages
            .iter()
            .map(|passage| passage.as_ref())
            .collect::<Vec<_>>()
            .join(" ");
        let doc = NewDocument {
            url: Url::parse(url).unwrap(),
            title: title.to_owned(),
            markdown: text.clone(),
            text,
            passages: passages
                .iter()
                .map(|passage| passage.as_ref().to_owned())
                .collect(),
            fetched_at,
            source: DocSource::AgentFetch,
        };
        store.upsert(&doc).unwrap();
    }

    fn seeded_store() -> Store {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://example.com/tokio",
            "Tokio runtime",
            &["Async runtime for Rust."],
            100,
        );
        add_doc(
            &mut store,
            "https://example.com/other",
            "Other notes",
            &["We used tokio once here."],
            100,
        );
        store
    }

    fn last_accessed(store: &Store, url: &str) -> i64 {
        store
            .conn()
            .query_row(
                "SELECT last_accessed FROM documents WHERE url = ?1",
                [url],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn found(store: &Store, q: &str) -> usize {
        search_docs(store, q, 10).unwrap().len()
    }

    #[test]
    fn japanese_substring() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://e.com/jp",
            "東京",
            &["東京タワーに行く"],
            1,
        );
        assert_eq!(found(&store, "タワー"), 1);
        assert_eq!(found(&store, "京"), 1);
    }

    #[test]
    fn chinese_words() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://e.com/zh",
            "t",
            &["我们在北京大学学习"],
            1,
        );
        for q in ["北京", "大学", "京大"] {
            assert_eq!(found(&store, q), 1, "{q}");
        }
    }

    #[test]
    fn korean_word() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://e.com/ko",
            "t",
            &["서울특별시 여행 정보"],
            1,
        );
        assert_eq!(found(&store, "서울"), 1);
    }

    #[test]
    fn replace_with_cjk_text_leaves_no_ghost_hits() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://e.com/x",
            "東京",
            &["東京タワーに行く"],
            1,
        );
        assert_eq!(found(&store, "タワー"), 1);
        add_doc(&mut store, "https://e.com/x", "plain", &["latin only"], 2);
        assert_eq!(found(&store, "タワー"), 0);
        assert_eq!(found(&store, "東京"), 0);
    }

    #[test]
    fn fts_query_never_errors() {
        for q in [
            "\"",
            "a*",
            "-b",
            "AND",
            "NEAR(",
            "(x",
            "c++",
            "🔥 rust",
            "東京 タワー",
            "",
            "   ",
        ] {
            let store = seeded_store();
            assert!(search_docs(&store, q, 10).is_ok(), "{q:?}");
        }
    }

    #[test]
    fn fts_query_quotes_terms_and_drops_symbol_only_tokens() {
        assert_eq!(
            fts_query("tokio runtime"),
            Some("\"tokio\" \"runtime\"".to_owned())
        );
        assert_eq!(fts_query("a\"b 🔥"), Some("\"a\"\"b\"".to_owned()));
        assert_eq!(fts_query("\"  ---  🔥"), None);
    }

    #[test]
    fn est_tokens_rounds_up() {
        assert_eq!(est_tokens(""), 0);
        assert_eq!(est_tokens("abcd"), 1);
        assert_eq!(est_tokens("abcde"), 2);
        assert_eq!(est_tokens("東"), 1);
    }

    #[test]
    fn ranks_title_and_body_matches() {
        let store = seeded_store();
        let hits = search_docs(&store, "tokio", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].url.as_str(), "https://example.com/tokio");
        assert!(hits[0].score >= hits[1].score);
    }

    #[test]
    fn falls_back_to_or_when_and_matches_nothing() {
        let store = seeded_store();
        let hits = search_docs(&store, "tokio nonexistentterm", 10).unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn one_hit_per_document() {
        let mut store = seeded_store();
        let filler = "lorem ipsum dolor sit amet ".repeat(8);
        let mut passages = vec!["the needle only".to_owned()];
        for i in 0..4 {
            passages.push(format!("needle {filler} variant {i}"));
        }
        add_doc(
            &mut store,
            "https://example.com/many",
            "Many passages",
            &passages,
            100,
        );

        let hits = search_docs(&store, "needle", 10).unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url.as_str(), "https://example.com/many");
        assert!(hits[0].snippet.chars().count() <= 300);
        assert_eq!(hits[0].snippet, "the needle only");
    }

    #[test]
    fn passages_respect_token_budget() {
        let mut store = seeded_store();
        let passages = (0..6)
            .map(|i| format!("budget {i} {}", "word ".repeat(20)))
            .collect::<Vec<_>>();
        add_doc(
            &mut store,
            "https://example.com/budget",
            "Budget",
            &passages,
            100,
        );

        let hits = search_passages(&store, "budget", 100, 20).unwrap();

        assert!(!hits.is_empty());
        assert!(hits.iter().map(|hit| hit.est_tokens).sum::<usize>() <= 100);
        assert!(
            hits.iter()
                .all(|hit| hit.est_tokens == est_tokens(&hit.text))
        );
    }

    #[test]
    fn passages_skip_what_does_not_fit() {
        let mut store = seeded_store();
        let mut big = "budget ".repeat(30);
        big.push_str(&"filler ".repeat(20));
        add_doc(
            &mut store,
            "https://example.com/big",
            "Big",
            &[big, "budget tiny".to_owned()],
            100,
        );

        let hits = search_passages(&store, "budget", 10, 20).unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "budget tiny");
    }

    #[test]
    fn passages_respect_max_count() {
        let mut store = seeded_store();
        let passages = (0..5)
            .map(|i| format!("cap number {i}"))
            .collect::<Vec<_>>();
        add_doc(&mut store, "https://example.com/cap", "Cap", &passages, 100);

        let hits = search_passages(&store, "cap", 100_000, 2).unwrap();

        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn hits_touch_documents() {
        let mut store = seeded_store();
        add_doc(
            &mut store,
            "https://example.com/unrelated",
            "Unrelated",
            &["nothing to see"],
            100,
        );
        // Upserts stamp last_accessed with now(); rewind so touch is provable.
        store
            .conn()
            .execute("UPDATE documents SET last_accessed = fetched_at", [])
            .unwrap();

        let before = last_accessed(&store, "https://example.com/tokio");
        let hits = search_docs(&store, "tokio", 10).unwrap();

        assert_eq!(hits.len(), 2);
        assert!(last_accessed(&store, "https://example.com/tokio") > before);
        assert!(last_accessed(&store, "https://example.com/other") > before);
        assert_eq!(last_accessed(&store, "https://example.com/unrelated"), 100);
    }

    fn doc_id(store: &Store, url: &str) -> i64 {
        store
            .conn()
            .query_row("SELECT id FROM documents WHERE url = ?1", [url], |row| {
                row.get(0)
            })
            .unwrap()
    }

    /// Registers a package version linked to the documents at `urls`, returning its id.
    fn linked(store: &mut Store, name: &str, version: &str, urls: &[&str]) -> i64 {
        let package = crate::docs::PackageRef {
            ecosystem: crate::docs::Ecosystem::Crates,
            name: name.to_owned(),
            version: version.to_owned(),
        };
        let id = store
            .upsert_package(
                &package,
                "crates",
                &format!("https://docs.rs/{name}/{version}"),
            )
            .unwrap();
        let ids = urls
            .iter()
            .map(|url| doc_id(store, url))
            .collect::<Vec<_>>();
        store.link_docs(id, &ids).unwrap();
        id
    }

    #[test]
    fn only_returns_passages_of_that_package() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://docs.rs/demo/1.0.0",
            "Demo 1",
            &["derive macro docs"],
            1,
        );
        add_doc(
            &mut store,
            "https://docs.rs/demo/2.0.0",
            "Demo 2",
            &["derive macro docs"],
            1,
        );
        let v1 = linked(&mut store, "demo", "1.0.0", &["https://docs.rs/demo/1.0.0"]);
        let v2 = linked(&mut store, "demo", "2.0.0", &["https://docs.rs/demo/2.0.0"]);

        for (package, url) in [
            (v1, "https://docs.rs/demo/1.0.0"),
            (v2, "https://docs.rs/demo/2.0.0"),
        ] {
            let hits = search_package_passages(&store, package, "derive", 10_000, 10).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].url.as_str(), url);
        }
    }

    #[test]
    fn scoped_respects_budget_and_count() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let passages = (0..5)
            .map(|i| format!("capped {i} {}", "word ".repeat(20)))
            .collect::<Vec<_>>();
        add_doc(&mut store, "https://docs.rs/cap/1.0.0", "Cap", &passages, 1);
        let package = linked(&mut store, "cap", "1.0.0", &["https://docs.rs/cap/1.0.0"]);

        let hits = search_package_passages(&store, package, "capped", 100, 2).unwrap();

        assert_eq!(hits.len(), 2);
        assert!(hits.iter().map(|hit| hit.est_tokens).sum::<usize>() <= 100);
    }

    #[test]
    fn scoped_fts_query_never_errors() {
        let mut store = seeded_store();
        let package = linked(
            &mut store,
            "demo",
            "1.0.0",
            &["https://example.com/tokio", "https://example.com/other"],
        );
        for q in [
            "\"",
            "a*",
            "-b",
            "AND",
            "NEAR(",
            "(x",
            "c++",
            "🔥 rust",
            "東京 タワー",
            "",
            "   ",
        ] {
            assert!(
                search_package_passages(&store, package, q, 1_000, 10).is_ok(),
                "{q:?}"
            );
        }
    }

    #[test]
    fn scoped_hits_touch_documents() {
        let mut store = seeded_store();
        add_doc(
            &mut store,
            "https://example.com/outside",
            "Outside",
            &["tokio elsewhere"],
            100,
        );
        let package = linked(
            &mut store,
            "demo",
            "1.0.0",
            &["https://example.com/tokio", "https://example.com/other"],
        );
        // Upserts stamp last_accessed with now(); rewind so touch is provable.
        store
            .conn()
            .execute("UPDATE documents SET last_accessed = fetched_at", [])
            .unwrap();

        let before = last_accessed(&store, "https://example.com/tokio");
        let hits = search_package_passages(&store, package, "tokio", 10_000, 10).unwrap();

        assert_eq!(hits.len(), 2);
        assert!(last_accessed(&store, "https://example.com/tokio") > before);
        assert!(last_accessed(&store, "https://example.com/other") > before);
        assert_eq!(last_accessed(&store, "https://example.com/outside"), 100);
    }

    #[test]
    fn unlinked_documents_never_returned() {
        let mut store = seeded_store();
        let package = linked(&mut store, "demo", "1.0.0", &["https://example.com/tokio"]);

        let hits = search_package_passages(&store, package, "tokio", 10_000, 10).unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url.as_str(), "https://example.com/tokio");
    }

    #[test]
    fn count_matches_counts_distinct_documents_with_or_fallback() {
        let store = seeded_store();
        assert_eq!(count_matches(&store, "tokio").unwrap(), 2);
        assert_eq!(count_matches(&store, "runtime").unwrap(), 1);
        // AND finds nothing, so the OR fallback counts both documents.
        assert_eq!(count_matches(&store, "runtime notes").unwrap(), 2);
        assert_eq!(count_matches(&store, "zzz").unwrap(), 0);
        assert_eq!(count_matches(&store, "  ").unwrap(), 0);
    }
}
