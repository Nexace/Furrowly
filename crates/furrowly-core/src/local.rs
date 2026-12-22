//! Local BM25 search over the document store.

use std::collections::{HashMap, HashSet};

use rusqlite::OptionalExtension;
use rusqlite::types::Value;

use crate::filters::SearchFilters;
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
    pub published_at: Option<i64>,
    pub lang: Option<String>,
}

/// Optional filters over stored document metadata.
#[derive(Debug, Clone, Default)]
pub struct LocalFilter {
    pub include_domains: Vec<String>,
    pub exclude_domains: Vec<String>,
    pub published_from: Option<i64>,
    pub published_to: Option<i64>,
    pub language: Option<String>,
}

impl LocalFilter {
    /// Translate provider-agnostic filters; `now` is epoch seconds.
    pub fn from_filters(f: &SearchFilters, now: i64) -> LocalFilter {
        let start = f
            .date_from
            .and_then(|date| date.and_hms_opt(0, 0, 0))
            .map(|day| day.and_utc().timestamp());
        let end = f
            .date_to
            .and_then(|date| date.and_hms_opt(23, 59, 59))
            .map(|day| day.and_utc().timestamp());
        LocalFilter {
            include_domains: f
                .include_domains
                .iter()
                .map(|domain| domain.to_ascii_lowercase())
                .collect(),
            exclude_domains: f
                .exclude_domains
                .iter()
                .map(|domain| domain.to_ascii_lowercase())
                .collect(),
            published_from: f
                .recency_days
                .map_or(start, |days| Some(now - i64::from(days) * 86_400)),
            published_to: end,
            language: f.language.as_deref().map(str::to_lowercase),
        }
    }
}

impl LocalFilter {
    /// This filter for the vector scan, which applies it before ranking.
    pub fn scan_filter(&self) -> crate::semantic::codec::DocFilter {
        let (conditions, args) = filter_sql(self);
        crate::semantic::codec::DocFilter { conditions, args }
    }
}

/// A matching passage, largest score first.
#[derive(Debug, serde::Serialize, Clone)]
pub struct PassageHit {
    pub url: Url,
    pub title: String,
    pub text: String,
    pub fetched_at: i64,
    pub est_tokens: usize,
    /// A document dropped as a near-duplicate of this kept hit (its URL).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_from: Vec<String>,
    pub doc_id: i64,
    pub ordinal: usize,
    /// The document's content hash when the hit was produced.
    pub content_hash: String,
}

/// Stable citation ref for one passage: `doc:{doc_id}#p{ordinal}` (ordinal 0-based).
pub fn passage_ref(doc_id: i64, ordinal: usize) -> String {
    format!("doc:{doc_id}#p{ordinal}")
}

fn normalized_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Near-duplicate test: equal normalized text, or word 3-gram Jaccard >= 0.85.
fn near_duplicate(a: &str, b: &str) -> bool {
    let (wa, wb) = (normalized_words(a), normalized_words(b));
    if wa == wb {
        return true;
    }
    if wa.len() < 3 || wb.len() < 3 {
        return false;
    }
    let grams = |w: &[String]| {
        w.windows(3)
            .map(|g| g.join(" "))
            .collect::<std::collections::HashSet<_>>()
    };
    let (ga, gb) = (grams(&wa), grams(&wb));
    let inter = ga.intersection(&gb).count();
    let union = ga.union(&gb).count();
    union > 0 && inter * 100 >= union * 85
}

/// Drop near-duplicate hits, keeping the first (highest ranked) and recording each dropped
/// hit's URL in the kept hit's `also_from`. Returns (kept, dropped count).
pub fn dedupe_passages(hits: Vec<PassageHit>) -> (Vec<PassageHit>, usize) {
    let mut kept: Vec<PassageHit> = Vec::new();
    let mut dropped = 0;
    for hit in hits {
        match kept.iter_mut().find(|k| near_duplicate(&k.text, &hit.text)) {
            Some(k) => {
                k.also_from.push(hit.url.to_string());
                dropped += 1;
            }
            None => kept.push(hit),
        }
    }
    (kept, dropped)
}

/// One stored passage by stable ref parts.
pub fn passage_at(
    store: &Store,
    doc_id: i64,
    ordinal: usize,
) -> Result<Option<PassageHit>, StoreError> {
    let mut stmt = store.conn().prepare(
        "SELECT d.url, d.title, p.text, d.fetched_at, d.content_hash FROM passages p \
         JOIN documents d ON d.id = p.doc_id WHERE p.doc_id = ?1 AND p.ordinal = ?2",
    )?;
    let mut rows = stmt.query(rusqlite::params![doc_id, ordinal as i64])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let text: String = row.get(2)?;
    Ok(Some(PassageHit {
        url: Url::parse(&row.get::<_, String>(0)?)?,
        title: row.get(1)?,
        est_tokens: est_tokens(&text),
        fetched_at: row.get(3)?,
        content_hash: row.get(4)?,
        text,
        also_from: Vec::new(),
        doc_id,
        ordinal,
    }))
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

/// Take hits in rank order while the token budget and passage count allow.
/// A skipped oversized hit does not stop the scan; a later, smaller hit can
/// still fit.
pub fn take_within_budget(
    hits: Vec<PassageHit>,
    token_budget: usize,
    max_passages: usize,
) -> Vec<PassageHit> {
    let mut remaining = token_budget;
    let mut taken = Vec::new();
    for hit in hits {
        if taken.len() >= max_passages {
            break;
        }
        if hit.est_tokens > remaining {
            continue;
        }
        remaining -= hit.est_tokens;
        taken.push(hit);
    }
    taken
}

/// Pair each item with its score and sort by score descending, stable, with
/// NaN scores last. A length mismatch returns `items` unchanged.
pub fn apply_scores<T>(items: Vec<T>, scores: &[f32]) -> Vec<T> {
    if items.len() != scores.len() {
        return items;
    }
    let mut scored = items
        .into_iter()
        .zip(scores.iter().copied())
        .collect::<Vec<_>>();
    scored.sort_by(|a, b| match (a.1.is_nan(), b.1.is_nan()) {
        (false, false) => b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal),
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (true, true) => std::cmp::Ordering::Equal,
    });
    scored.into_iter().map(|(item, _)| item).collect()
}

/// A matching document with the full text of its best-matching passage.
#[derive(Debug)]
pub struct Candidate {
    pub doc_id: i64,
    pub hit: LocalHit,
    pub passage: String,
}

/// Search documents by BM25 (title weighted 5x), best match first. Each
/// returned document gets a snippet from its best-matching passage and its
/// `last_accessed` refreshed.
pub fn search_docs(store: &Store, query: &str, limit: usize) -> Result<Vec<LocalHit>, StoreError> {
    Ok(search_candidates(store, query, limit)?
        .into_iter()
        .map(|candidate| candidate.hit)
        .collect())
}

/// Like [`search_docs`], also returning the full text of each document's best-matching passage.
pub fn search_candidates(
    store: &Store,
    query: &str,
    k: usize,
) -> Result<Vec<Candidate>, StoreError> {
    candidates_matching(store, query, k, &LocalFilter::default(), &|_| false, true)
}

/// Like [`search_docs`], keeping only documents that match the metadata filter.
pub fn search_docs_filtered(
    store: &Store,
    query: &str,
    limit: usize,
    f: &LocalFilter,
) -> Result<Vec<LocalHit>, StoreError> {
    search_docs_matching(store, query, limit, f, &|_| false, true)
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
    search_docs_matching(
        store,
        query,
        limit,
        &LocalFilter::default(),
        blocked,
        count_access,
    )
}

pub fn search_docs_matching(
    store: &Store,
    query: &str,
    limit: usize,
    f: &LocalFilter,
    blocked: &dyn Fn(&str) -> bool,
    count_access: bool,
) -> Result<Vec<LocalHit>, StoreError> {
    Ok(
        candidates_matching(store, query, limit, f, blocked, count_access)?
            .into_iter()
            .map(|candidate| candidate.hit)
            .collect(),
    )
}

/// [`search_candidates`] under a metadata filter, a host block list and the access-count setting.
pub fn candidates_matching(
    store: &Store,
    query: &str,
    limit: usize,
    f: &LocalFilter,
    blocked: &dyn Fn(&str) -> bool,
    count_access: bool,
) -> Result<Vec<Candidate>, StoreError> {
    let candidates = candidates_untouched(store, query, limit, f, blocked)?;
    touch_candidates(store, &candidates, count_access);
    Ok(candidates)
}

/// [`candidates_matching`] without the `last_accessed` refresh: for a caller that fuses the
/// candidates with others and touches what it returns with [`touch_candidates`].
pub fn candidates_untouched(
    store: &Store,
    query: &str,
    limit: usize,
    f: &LocalFilter,
    blocked: &dyn Fn(&str) -> bool,
) -> Result<Vec<Candidate>, StoreError> {
    let rows = ranked_hits(store, &terms(query), None, f, blocked)?;
    take_candidates(rows, limit, blocked)
}

/// What [`candidates_matching`] does to the documents it returns: refresh `last_accessed`, and
/// count the access when `count_access` (`ranking.personalize`). Best-effort.
pub fn touch_candidates(store: &Store, candidates: &[Candidate], count_access: bool) {
    let ids: Vec<i64> = candidates.iter().map(|c| c.doc_id).collect();
    touch(store, &ids, count_access);
}

/// Like [`candidates_matching`] but a document matches when it holds any one of the words of
/// `query` (no all-words attempt first): the shape a "more like this" query needs, where the
/// source page itself would otherwise be the only all-words match. Steps the ranked passage
/// rows once, lazily, and stops at `limit` distinct documents the caller may see: rows of
/// hidden hosts neither use up the limit nor are kept, and later rows of a document already
/// taken are dropped. Does not refresh `last_accessed`: "more like this" is no access signal.
pub fn candidates_any_term(
    store: &Store,
    query: &str,
    limit: usize,
    f: &LocalFilter,
    blocked: &dyn Fn(&str) -> bool,
) -> Result<Vec<Candidate>, StoreError> {
    let terms = terms(query);
    if terms.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    ranked_each(store, &terms.join(" OR "), None, f, &mut |row| {
        if !row_hidden(&row, blocked) && seen.insert(row.doc_id) {
            rows.push(row);
        }
        rows.len() < limit
    })?;
    take_candidates(rows, limit, blocked)
}

fn take_candidates(
    rows: Vec<Ranked>,
    limit: usize,
    blocked: &dyn Fn(&str) -> bool,
) -> Result<Vec<Candidate>, StoreError> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        if candidates.len() >= limit {
            break;
        }
        let url = Url::parse(&row.url)?;
        if url.host_str().is_some_and(blocked) || !seen.insert(row.doc_id) {
            continue;
        }
        candidates.push(Candidate {
            doc_id: row.doc_id,
            hit: LocalHit {
                url,
                title: row.title,
                snippet: snippet(&row.text),
                fetched_at: row.fetched_at,
                score: row.score,
                published_at: row.published_at,
                lang: row.lang,
            },
            passage: row.text,
        });
    }
    Ok(candidates)
}

/// Turn vector-search results `(doc_id, cosine)` into candidates, keeping input order. Applies
/// the metadata filter and host block list like [`candidates_matching`]; a document that was
/// deleted or filtered out is dropped. The passage is the one that scores best against `query`
/// under `model` (the first passage when its vectors are missing or stale) and the snippet is the
/// shared [`snippet`] of it, as in [`candidates_matching`]. Does not refresh `last_accessed`:
/// callers touch the documents they actually return.
pub fn hits_for_docs(
    store: &Store,
    model: &str,
    query: &[f32],
    ids: &[(i64, f32)],
    filter: &LocalFilter,
    blocked: &dyn Fn(&str) -> bool,
) -> Result<Vec<Candidate>, StoreError> {
    let (conditions, filter_args) = filter_sql(filter);
    // `?2` is unused here (the shared filter SQL binds from `?3`); it is pinned to NULL.
    let mut sql = String::from(
        "SELECT url, title, fetched_at, published_at, lang FROM documents
         WHERE id = ?1 AND ?2 IS NULL",
    );
    for condition in &conditions {
        sql.push_str(" AND ");
        sql.push_str(condition);
    }
    let mut meta = store.conn().prepare(&sql)?;
    // `fresh`: the vectors belong to the document's current content and this generation.
    let mut vecs = store.conn().prepare(
        "SELECT v.vecs, v.content_hash = d.content_hash AND v.model_version = ?3
                AND v.chunker_version = ?4 AND v.dims = ?5
         FROM doc_vectors v JOIN documents d ON d.id = v.doc_id
         WHERE v.doc_id = ?1 AND v.model = ?2",
    )?;
    let generation = (
        crate::semantic::codec::model_version(model),
        crate::chunk::CHUNKER_VERSION,
        crate::semantic::codec::DIMS as i64,
    );
    let mut passage = store.conn().prepare(
        "SELECT text FROM passages WHERE doc_id = ?1 ORDER BY ordinal LIMIT 1 OFFSET ?2",
    )?;
    let unit = crate::semantic::codec::unit_query(query);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for &(doc_id, score) in ids {
        if !seen.insert(doc_id) {
            continue;
        }
        let args = [Value::Integer(doc_id), Value::Null]
            .into_iter()
            .chain(filter_args.iter().cloned());
        let row = meta
            .query_row(rusqlite::params_from_iter(args), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .optional()?;
        let Some((url, title, fetched_at, published_at, lang)) = row else {
            continue;
        };
        let url = Url::parse(&url)?;
        if url.host_str().is_some_and(blocked) {
            continue;
        }
        let best = match &unit {
            Some(unit) => {
                let stored = vecs
                    .query_row(
                        rusqlite::params![doc_id, model, generation.0, generation.1, generation.2],
                        |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, bool>(1)?)),
                    )
                    .optional()?;
                match stored {
                    // The match came from vectors of other content: never evidence for it. The
                    // keyword side still serves the document.
                    Some((_, false)) => continue,
                    Some((blob, true)) => crate::semantic::codec::score_packed(&blob, unit)
                        .map_or(0, |(index, _)| index),
                    // The row was deleted since the scan (the page changed in between): the
                    // match was for text this page no longer has.
                    None => continue,
                }
            }
            None => 0,
        };
        let mut nth = |n: usize| {
            passage
                .query_row(rusqlite::params![doc_id, n as i64], |row| {
                    row.get::<_, String>(0)
                })
                .optional()
        };
        // Stale vectors (the document changed after embedding) can point past its last passage.
        let text = match nth(best)? {
            Some(text) => Some(text),
            None if best > 0 => nth(0)?,
            None => None,
        };
        let Some(text) = text else {
            continue;
        };
        out.push(Candidate {
            doc_id,
            hit: LocalHit {
                url,
                title,
                snippet: snippet(&text),
                fetched_at,
                score: f64::from(score),
                published_at,
                lang,
            },
            passage: text,
        });
    }
    Ok(out)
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

/// Distinct documents matching `query` (same AND-then-OR fallback as the search), leaving out
/// every document on a host for which `blocked` is true (the hosts search hides), so the count
/// says nothing about the text of hidden pages. `None` when nothing is hidden: one count, with
/// no per-host grouping.
pub fn count_matches(
    store: &Store,
    query: &str,
    blocked: Option<&dyn Fn(&str) -> bool>,
) -> Result<u64, StoreError> {
    let terms = terms(query);
    if terms.is_empty() {
        return Ok(0);
    }
    let count = |fts: &str| -> Result<u64, StoreError> {
        let Some(blocked) = blocked else {
            let n: i64 = store.conn().query_row(
                "SELECT count(DISTINCT p.doc_id) FROM passages_fts
                 JOIN passages p ON p.id = passages_fts.rowid
                 WHERE passages_fts MATCH ?1",
                [fts],
                |row| row.get(0),
            )?;
            return Ok(u64::try_from(n).unwrap_or(0));
        };
        let mut stmt = store.conn().prepare(
            "SELECT d.host, count(DISTINCT p.doc_id) FROM passages_fts
             JOIN passages p ON p.id = passages_fts.rowid
             JOIN documents d ON d.id = p.doc_id
             WHERE passages_fts MATCH ?1
             GROUP BY d.host",
        )?;
        let rows = stmt.query_map([fts], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut total = 0u64;
        for row in rows {
            let (host, n) = row?;
            if host.as_deref().is_some_and(|h| blocked(bare_host(h))) {
                continue;
            }
            total += u64::try_from(n).unwrap_or(0);
        }
        Ok(total)
    };
    let all = count(&terms.join(" "))?;
    if all == 0 && terms.len() > 1 {
        return count(&terms.join(" OR "));
    }
    Ok(all)
}

/// Ids of the stored documents on a host for which `blocked` is true. A nearest-neighbour scan
/// asks for this many more neighbours and drops these ids, so hidden pages near the query do
/// not use up its depth.
pub fn hidden_doc_ids(
    store: &Store,
    blocked: &dyn Fn(&str) -> bool,
) -> Result<HashSet<i64>, StoreError> {
    let hosts: Vec<String> = {
        let mut stmt = store
            .conn()
            .prepare("SELECT host FROM documents WHERE host IS NOT NULL GROUP BY host")?;
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut ids = HashSet::new();
    let mut stmt = store
        .conn()
        .prepare("SELECT id FROM documents WHERE host = ?1")?;
    for host in hosts.iter().filter(|h| blocked(bare_host(h))) {
        for id in stmt.query_map([host], |row| row.get::<_, i64>(0))? {
            ids.insert(id?);
        }
    }
    Ok(ids)
}

/// The host of a `documents.host` value (`host_key`: the URL's host, then `:port` when the
/// URL has one), as `Url::host_str` gives it and `Prefs::is_blocked` takes it.
fn bare_host(key: &str) -> &str {
    match key.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => key,
    }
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
    search_passages_filtered(
        store,
        query,
        token_budget,
        max_passages,
        &LocalFilter::default(),
    )
}

/// Like [`search_passages`], keeping only documents that match the metadata filter.
pub fn search_passages_filtered(
    store: &Store,
    query: &str,
    token_budget: usize,
    max_passages: usize,
    f: &LocalFilter,
) -> Result<Vec<PassageHit>, StoreError> {
    passage_hits(
        store,
        query,
        token_budget,
        max_passages,
        f,
        &|_| false,
        Some(true),
        None,
    )
}

/// Like [`search_passages`], skipping hosts for which `blocked` is true; see [`search_docs_with`].
/// `count_access: None` leaves `last_accessed` and `access_count` untouched.
pub fn search_passages_with(
    store: &Store,
    query: &str,
    token_budget: usize,
    max_passages: usize,
    blocked: &dyn Fn(&str) -> bool,
    count_access: Option<bool>,
) -> Result<Vec<PassageHit>, StoreError> {
    passage_hits(
        store,
        query,
        token_budget,
        max_passages,
        &LocalFilter::default(),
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
    search_package_passages_except(
        store,
        package_id,
        query,
        token_budget,
        max_passages,
        &|_| false,
    )
}

/// [`search_package_passages`] without passages whose host `blocked` matches (the check
/// search makes for blocked and excluded hosts).
pub fn search_package_passages_except(
    store: &Store,
    package_id: i64,
    query: &str,
    token_budget: usize,
    max_passages: usize,
    blocked: &dyn Fn(&str) -> bool,
) -> Result<Vec<PassageHit>, StoreError> {
    passage_hits(
        store,
        query,
        token_budget,
        max_passages,
        &LocalFilter::default(),
        blocked,
        Some(true),
        Some(package_id),
    )
}

/// Shared passage search: rank order, budget and count caps, and optional package and metadata
/// filters.
#[allow(clippy::too_many_arguments)]
fn passage_hits(
    store: &Store,
    query: &str,
    token_budget: usize,
    max_passages: usize,
    f: &LocalFilter,
    blocked: &dyn Fn(&str) -> bool,
    count_access: Option<bool>,
    package_id: Option<i64>,
) -> Result<Vec<PassageHit>, StoreError> {
    let mut hits = Vec::new();
    let mut ids = HashMap::new();
    for row in ranked_hits(store, &terms(query), package_id, f, blocked)? {
        let url = Url::parse(&row.url)?;
        if url.host_str().is_some_and(blocked) {
            continue;
        }
        let est_tokens = est_tokens(&row.text);
        ids.insert(url.clone(), row.doc_id);
        hits.push(PassageHit {
            url,
            title: row.title,
            text: row.text,
            fetched_at: row.fetched_at,
            est_tokens,
            also_from: Vec::new(),
            doc_id: row.doc_id,
            ordinal: row.ordinal,
            content_hash: row.content_hash,
        });
    }
    let hits = take_within_budget(hits, token_budget, max_passages);
    let touched = hits
        .iter()
        .filter_map(|hit| ids.get(&hit.url).copied())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if let Some(count_access) = count_access {
        touch(store, &touched, count_access);
    }
    Ok(hits)
}

/// A document and its passages in ordinal order.
#[derive(Debug)]
pub struct DocPassages {
    pub url: Url,
    pub title: String,
    pub fetched_at: i64,
    pub passages: Vec<String>,
}

/// Fetch a document's passages in ordinal order; `None` when nothing has that URL.
pub fn document_passages(store: &Store, url: &Url) -> Result<Option<DocPassages>, StoreError> {
    let Some(doc) = store.doc_by_url(url)? else {
        return Ok(None);
    };
    let mut stmt = store
        .conn()
        .prepare("SELECT text FROM passages WHERE doc_id = ?1 ORDER BY ordinal")?;
    let passages = stmt
        .query_map([doc.id], |row| row.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(Some(DocPassages {
        url: doc.url,
        title: doc.title,
        fetched_at: doc.fetched_at,
        passages,
    }))
}

struct Ranked {
    doc_id: i64,
    url: String,
    title: String,
    fetched_at: i64,
    published_at: Option<i64>,
    lang: Option<String>,
    text: String,
    score: f64,
    ordinal: usize,
    content_hash: String,
}

/// Quoted phrases for every token that has a letter or digit, with inner `"`
/// doubled so FTS5 cannot read user text as syntax.
fn terms(user: &str) -> Vec<String> {
    user.split_whitespace()
        .filter(|token| token.chars().any(char::is_alphanumeric))
        .map(crate::cjk::fts_term)
        .collect()
}

/// Run the AND query; when it matches no document the caller may see (every match is on a host
/// for which `blocked` is true, or there is none), retry any term (OR). Deciding on the visible
/// matches keeps hidden pages from changing what a caller gets.
fn ranked_hits(
    store: &Store,
    terms: &[String],
    package_id: Option<i64>,
    filter: &LocalFilter,
    blocked: &dyn Fn(&str) -> bool,
) -> Result<Vec<Ranked>, StoreError> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let rows = ranked(store, &terms.join(" "), package_id, filter)?;
    if terms.len() > 1 && rows.iter().all(|row| row_hidden(row, blocked)) {
        return ranked(store, &terms.join(" OR "), package_id, filter);
    }
    Ok(rows)
}

/// The row's document is on a host for which `blocked` is true (a URL that does not parse is
/// left to the caller, which fails on it).
fn row_hidden(row: &Ranked, blocked: &dyn Fn(&str) -> bool) -> bool {
    Url::parse(&row.url)
        .ok()
        .and_then(|url| url.host_str().map(blocked))
        .unwrap_or(false)
}

fn ranked(
    store: &Store,
    fts: &str,
    package_id: Option<i64>,
    filter: &LocalFilter,
) -> Result<Vec<Ranked>, StoreError> {
    let mut rows = Vec::new();
    ranked_each(store, fts, package_id, filter, &mut |row| {
        rows.push(row);
        true
    })?;
    Ok(rows)
}

/// The ranked passage rows of [`ranked`], read one at a time: `visit` gets each row in rank
/// order and returns whether to go on. One query and one sort, however early it stops.
fn ranked_each(
    store: &Store,
    fts: &str,
    package_id: Option<i64>,
    filter: &LocalFilter,
    visit: &mut dyn FnMut(Ranked) -> bool,
) -> Result<(), StoreError> {
    let (conditions, filter_args) = filter_sql(filter);
    let mut sql = String::from(
        "SELECT p.doc_id, d.url, d.title, d.fetched_at, d.published_at, d.lang, p.text,
                bm25(passages_fts, 12.0, 1.0) AS rank, p.ordinal, d.content_hash
         FROM passages_fts
         JOIN passages p ON p.id = passages_fts.rowid
         JOIN documents d ON d.id = p.doc_id
         WHERE passages_fts MATCH ?1
           AND (?2 IS NULL OR p.doc_id IN
                (SELECT doc_id FROM package_docs WHERE package_id = ?2))",
    );
    if !conditions.is_empty() {
        sql.push_str(" AND ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(" ORDER BY rank, p.id");
    let mut stmt = store.conn().prepare(&sql)?;
    let mut args = vec![
        Value::Text(fts.to_owned()),
        package_id.map_or(Value::Null, Value::Integer),
    ];
    args.extend(filter_args);
    let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
    while let Some(row) = rows.next()? {
        let ranked = Ranked {
            doc_id: row.get(0)?,
            url: row.get(1)?,
            title: row.get(2)?,
            fetched_at: row.get(3)?,
            published_at: row.get(4)?,
            lang: row.get(5)?,
            text: row.get(6)?,
            // bm25 is more negative for better matches.
            score: -row.get::<_, f64>(7)?,
            ordinal: row.get::<_, i64>(8)? as usize,
            content_hash: row.get(9)?,
        };
        if !visit(ranked) {
            break;
        }
    }
    Ok(())
}

/// SQL predicates over `documents` for `filter`, with values bound as `?3`, `?4`, …
fn filter_sql(filter: &LocalFilter) -> (Vec<String>, Vec<Value>) {
    fn domain_clause(n: usize) -> String {
        format!(
            "(host = ?{n} OR (length(host) > length(?{n}) AND \
             substr(host, length(host) - length(?{n})) = '.' || ?{n}))"
        )
    }

    let mut clauses = Vec::new();
    let mut values = Vec::new();

    if !filter.include_domains.is_empty() {
        let mut any = Vec::with_capacity(filter.include_domains.len());
        for domain in &filter.include_domains {
            let n = values.len() + 3;
            values.push(Value::Text(domain.clone()));
            any.push(domain_clause(n));
        }
        clauses.push(format!("({})", any.join(" OR ")));
    }

    if !filter.exclude_domains.is_empty() {
        let mut any = Vec::with_capacity(filter.exclude_domains.len());
        for domain in &filter.exclude_domains {
            let n = values.len() + 3;
            values.push(Value::Text(domain.clone()));
            any.push(domain_clause(n));
        }
        clauses.push(format!("NOT ({})", any.join(" OR ")));
    }

    if let Some(language) = &filter.language {
        let n = values.len() + 3;
        values.push(Value::Text(language.clone()));
        clauses.push(format!(
            "(lang IS NULL OR lang = ?{n} OR substr(lang, 1, length(?{n}) + 1) = ?{n} || '-')"
        ));
    }

    match (filter.published_from, filter.published_to) {
        (Some(from), Some(to)) => {
            let n = values.len() + 3;
            values.push(Value::Integer(from));
            values.push(Value::Integer(to));
            clauses.push(format!(
                "(published_at IS NOT NULL AND published_at BETWEEN ?{n} AND ?{})",
                n + 1
            ));
        }
        (Some(from), None) => {
            let n = values.len() + 3;
            values.push(Value::Integer(from));
            clauses.push(format!(
                "(published_at IS NOT NULL AND published_at >= ?{n})"
            ));
        }
        (None, Some(to)) => {
            let n = values.len() + 3;
            values.push(Value::Integer(to));
            clauses.push(format!(
                "(published_at IS NOT NULL AND published_at <= ?{n})"
            ));
        }
        (None, None) => {}
    }

    (clauses, values)
}

/// The snippet is the best passage's plain text, capped at 300 characters.
fn snippet(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(300));
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if out.chars().count() >= 300 {
            break;
        }
        if c == '\\'
            && let Some(&next) = chars.peek()
            && next.is_ascii_punctuation()
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use chrono::NaiveDate;

    use crate::filters::SearchFilters;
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
    fn hits_for_docs_applies_filters_and_blocks() {
        use crate::semantic::codec::{DIMS, pack};

        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let long = "x".repeat(500);
        let basis = |i: usize| {
            let mut v = vec![0.0_f32; DIMS];
            v[i] = 1.0;
            v
        };
        let urls = [
            "https://keep.example.com/a",
            "https://blocked.test/b",
            "https://other.org/c",
        ];
        let mut ids = Vec::new();
        for url in urls {
            add_doc(&mut store, url, "T", &["first passage", long.as_str()], 1);
            let id = store
                .doc_by_url(&Url::parse(url).unwrap())
                .unwrap()
                .unwrap()
                .id;
            // Passage 1 (the long one) matches basis vector 1.
            store
                .put_doc_vectors(id, "m", &store.test_hash(id), &pack(&[basis(0), basis(1)]))
                .unwrap();
            ids.push((id, 0.5));
        }
        ids.push((9_999, 0.4));
        ids.push(ids[0]);
        let query = basis(1);
        let run = |filter: &LocalFilter, blocked: &dyn Fn(&str) -> bool| {
            hits_for_docs(&store, "m", &query, &ids, filter, blocked).unwrap()
        };

        let all = run(&LocalFilter::default(), &|_| false);
        assert_eq!(all.len(), 3, "missing id and duplicate dropped");
        assert_eq!(all[0].doc_id, ids[0].0);
        assert_eq!(all[0].passage, long);
        assert_eq!(all[0].hit.snippet.chars().count(), 300);
        assert_eq!(all[0].hit.url.as_str(), urls[0]);

        let blocked = run(&LocalFilter::default(), &|host| host == "blocked.test");
        let got: Vec<_> = blocked.iter().map(|c| c.hit.url.as_str()).collect();
        assert_eq!(got, [urls[0], urls[2]]);

        let filter = LocalFilter {
            include_domains: vec!["example.com".to_owned()],
            ..LocalFilter::default()
        };
        let got = run(&filter, &|_| false);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].hit.url.as_str(), urls[0]);

        let exclude = LocalFilter {
            exclude_domains: vec!["other.org".to_owned()],
            ..LocalFilter::default()
        };
        assert_eq!(run(&exclude, &|_| false).len(), 2);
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
        assert_eq!(count_matches(&store, "tokio", None).unwrap(), 2);
        assert_eq!(count_matches(&store, "runtime", None).unwrap(), 1);
        // AND finds nothing, so the OR fallback counts both documents.
        assert_eq!(count_matches(&store, "runtime notes", None).unwrap(), 2);
        assert_eq!(count_matches(&store, "zzz", Some(&|_| false)).unwrap(), 0);
        assert_eq!(count_matches(&store, "  ", None).unwrap(), 0);
    }

    #[test]
    fn count_matches_leaves_out_hidden_hosts_with_or_without_a_port() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        for url in [
            "https://seen.example/a",
            "https://hidden.example/a",
            "https://hidden.example:8443/b",
        ] {
            add_doc(&mut store, url, "rare", &["rare quokka"], 100);
        }
        let hidden = |h: &str| h == "hidden.example";
        assert_eq!(count_matches(&store, "quokka", None).unwrap(), 3);
        assert_eq!(
            count_matches(&store, "quokka", Some(&|_| false)).unwrap(),
            3
        );
        assert_eq!(count_matches(&store, "quokka", Some(&hidden)).unwrap(), 1);
        assert_eq!(
            count_matches(&store, "rare quokka", Some(&|_| true)).unwrap(),
            0
        );
        assert_eq!(bare_host("a.example:8080"), "a.example");
        assert_eq!(bare_host("[::1]:80"), "[::1]");
        assert_eq!(bare_host("[::1]"), "[::1]");
        assert_eq!(bare_host("a.example"), "a.example");
    }

    /// N7 sweep: the all-words attempt falls back to any word when only hidden documents hold
    /// all of them, exactly as when none does; and hidden documents ranked first do not use up
    /// the "any word" query's row cap.
    #[test]
    fn hidden_documents_decide_neither_the_fallback_nor_the_cap() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://hidden.example/all",
            "alpha beta",
            &["alpha beta"],
            100,
        );
        add_doc(
            &mut store,
            "https://seen.example/one",
            "notes",
            &["alpha only"],
            100,
        );
        let hidden = |h: &str| h == "hidden.example";
        let f = LocalFilter::default();
        let urls = |hits: Vec<Candidate>| {
            hits.into_iter()
                .map(|c| c.hit.url.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            urls(candidates_untouched(&store, "alpha beta", 10, &f, &hidden).unwrap()),
            ["https://seen.example/one"]
        );
        let passages =
            search_passages_with(&store, "alpha beta", usize::MAX, 10, &hidden, None).unwrap();
        let passages: Vec<&str> = passages.iter().map(|p| p.url.as_str()).collect();
        assert_eq!(passages, ["https://seen.example/one"]);

        for i in 0..12 {
            let url = format!("https://hidden.example/q{i}");
            add_doc(
                &mut store,
                &url,
                "quokka quokka",
                &["quokka quokka quokka"],
                100,
            );
        }
        add_doc(
            &mut store,
            "https://seen.example/q",
            "notes",
            &["one quokka among many other words here"],
            100,
        );
        assert_eq!(
            urls(candidates_any_term(&store, "quokka", 1, &f, &hidden).unwrap()),
            ["https://seen.example/q"]
        );
    }

    /// N9: the "any word" query takes distinct visible documents in rank order however many
    /// passages of one document come first, and stops at `limit`.
    #[test]
    fn any_term_takes_distinct_documents_past_many_passages_of_one() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let many = vec!["wombat wombat wombat"; 30];
        add_doc(
            &mut store,
            "https://seen.example/many",
            "wombat",
            &many,
            100,
        );
        add_doc(
            &mut store,
            "https://hidden.example/w",
            "wombat",
            &["wombat wombat"],
            100,
        );
        add_doc(
            &mut store,
            "https://seen.example/one",
            "notes",
            &["one wombat among many other words here"],
            100,
        );
        add_doc(
            &mut store,
            "https://seen.example/two",
            "notes",
            &["a single wombat in a much longer passage of other words here"],
            100,
        );
        let hidden = |h: &str| h == "hidden.example";
        let f = LocalFilter::default();
        let got: Vec<String> = candidates_any_term(&store, "wombat", 2, &f, &hidden)
            .unwrap()
            .into_iter()
            .map(|c| c.hit.url.to_string())
            .collect();
        assert_eq!(
            got,
            ["https://seen.example/many", "https://seen.example/one"]
        );
    }

    fn sorted_urls(hits: &[LocalHit]) -> Vec<&str> {
        let mut urls = hits.iter().map(|hit| hit.url.as_str()).collect::<Vec<_>>();
        urls.sort_unstable();
        urls
    }

    fn domain_store() -> Store {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        for url in [
            "https://example.com/tokio",
            "https://docs.example.com/tokio",
            "https://badexample.com/tokio",
        ] {
            add_doc(&mut store, url, "Tokio", &["tokio runtime"], 100);
        }
        store
    }

    #[test]
    fn include_domain_matches_subdomains_not_lookalikes() {
        let store = domain_store();
        let filter = LocalFilter {
            include_domains: vec!["example.com".to_owned()],
            ..LocalFilter::default()
        };

        let hits = search_docs_filtered(&store, "tokio", 10, &filter).unwrap();

        assert_eq!(
            sorted_urls(&hits),
            [
                "https://docs.example.com/tokio",
                "https://example.com/tokio"
            ]
        );
    }

    #[test]
    fn exclude_domain_removes_hits() {
        let store = domain_store();
        let filter = LocalFilter {
            exclude_domains: vec!["example.com".to_owned()],
            ..LocalFilter::default()
        };

        let hits = search_docs_filtered(&store, "tokio", 10, &filter).unwrap();

        assert_eq!(sorted_urls(&hits), ["https://badexample.com/tokio"]);
    }

    #[test]
    fn date_filter_drops_unknown_published() {
        let now = 1_000_000_000;
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        for (url, published_at) in [
            ("https://example.com/recent", Some(now - 86_400)),
            ("https://example.com/old", Some(now - 8 * 86_400)),
            ("https://example.com/unknown", None),
        ] {
            add_doc(&mut store, url, "Tokio", &["tokio runtime"], 100);
            let id = doc_id(&store, url);
            store.set_doc_meta(id, None, published_at).unwrap();
        }
        let filter = LocalFilter::from_filters(
            &SearchFilters {
                recency_days: Some(7),
                ..SearchFilters::default()
            },
            now,
        );

        let hits = search_docs_filtered(&store, "tokio", 10, &filter).unwrap();

        assert_eq!(sorted_urls(&hits), ["https://example.com/recent"]);
        assert_eq!(hits[0].published_at, Some(now - 86_400));
    }

    #[test]
    fn language_passes_unknown_and_prefix() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        for (url, lang) in [
            ("https://example.com/pt", Some("pt")),
            ("https://example.com/pt-br", Some("pt-br")),
            ("https://example.com/unknown", None),
            ("https://example.com/en", Some("en")),
        ] {
            add_doc(&mut store, url, "Tokio", &["tokio runtime"], 100);
            let id = doc_id(&store, url);
            store.set_doc_meta(id, lang, None).unwrap();
        }
        let filter = LocalFilter {
            language: Some("pt".to_owned()),
            ..LocalFilter::default()
        };

        let hits = search_docs_filtered(&store, "tokio", 10, &filter).unwrap();

        assert_eq!(
            sorted_urls(&hits),
            [
                "https://example.com/pt",
                "https://example.com/pt-br",
                "https://example.com/unknown"
            ]
        );
        assert!(hits.iter().all(|hit| hit.lang.as_deref() != Some("en")));
    }

    #[test]
    fn default_filter_matches_phase1_results() {
        let store = seeded_store();
        for query in ["tokio", "runtime", "other", "tokio nonexistentterm", "zzz"] {
            let phase1 = search_docs(&store, query, 10).unwrap();
            let filtered =
                search_docs_filtered(&store, query, 10, &LocalFilter::default()).unwrap();
            assert_eq!(phase1.len(), filtered.len(), "{query}");
            for (a, b) in phase1.iter().zip(&filtered) {
                assert_eq!(a.url, b.url, "{query}");
                assert_eq!(a.title, b.title, "{query}");
                assert_eq!(a.snippet, b.snippet, "{query}");
                assert_eq!(a.fetched_at, b.fetched_at, "{query}");
                assert_eq!(a.score.to_bits(), b.score.to_bits(), "{query}");
            }
        }
    }

    #[test]
    fn many_domains_bind_without_error() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://d42.test/tokio",
            "Tokio",
            &["tokio"],
            100,
        );
        let filter = LocalFilter {
            include_domains: (0..300).map(|i| format!("d{i}.test")).collect(),
            exclude_domains: (0..150).map(|i| format!("x{i}.test")).collect(),
            ..LocalFilter::default()
        };

        let hits = search_docs_filtered(&store, "tokio", 10, &filter).unwrap();

        assert_eq!(sorted_urls(&hits), ["https://d42.test/tokio"]);
    }

    #[test]
    fn from_filters_maps_recency_and_utc_day_bounds() {
        let recency = LocalFilter::from_filters(
            &SearchFilters {
                recency_days: Some(7),
                ..SearchFilters::default()
            },
            1_000_000,
        );
        assert_eq!(recency.published_from, Some(1_000_000 - 7 * 86_400));
        assert_eq!(recency.published_to, None);

        let range = LocalFilter::from_filters(
            &SearchFilters {
                date_from: NaiveDate::from_ymd_opt(2026, 3, 1),
                date_to: NaiveDate::from_ymd_opt(2026, 3, 2),
                ..SearchFilters::default()
            },
            0,
        );
        let start = NaiveDate::from_ymd_opt(2026, 3, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        let end = NaiveDate::from_ymd_opt(2026, 3, 2)
            .unwrap()
            .and_hms_opt(23, 59, 59)
            .unwrap()
            .and_utc()
            .timestamp();
        assert_eq!(range.published_from, Some(start));
        assert_eq!(range.published_to, Some(end));
    }

    fn passage_hit(text: &str) -> PassageHit {
        PassageHit {
            url: Url::parse("https://example.com/x").unwrap(),
            title: "T".to_owned(),
            text: text.to_owned(),
            fetched_at: 1,
            est_tokens: est_tokens(text),
            also_from: Vec::new(),
            doc_id: 1,
            ordinal: 0,
            content_hash: String::new(),
        }
    }

    #[test]
    fn candidates_match_search_docs_order() {
        let store = seeded_store();
        let docs = search_docs(&store, "tokio", 10).unwrap();
        let candidates = search_candidates(&store, "tokio", 10).unwrap();

        assert_eq!(docs.len(), candidates.len());
        for (doc, candidate) in docs.iter().zip(&candidates) {
            assert_eq!(doc.url, candidate.hit.url);
            assert_eq!(doc.score.to_bits(), candidate.hit.score.to_bits());
            assert_eq!(candidate.doc_id, doc_id(&store, doc.url.as_str()));
        }
    }

    #[test]
    fn candidate_passage_is_full_text() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let text = format!("needle {}", "x".repeat(1193));
        add_doc(&mut store, "https://example.com/long", "Long", &[text], 1);

        let candidates = search_candidates(&store, "needle", 10).unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].passage.chars().count(), 1200);
        assert!(candidates[0].hit.snippet.chars().count() <= 300);
    }

    #[test]
    fn take_within_budget_skips_oversize_keeps_order() {
        let hits = vec![
            passage_hit("aaaa "),
            passage_hit(&"bbbb ".repeat(10)),
            passage_hit("cccc cc"),
        ];

        let taken = take_within_budget(hits, 6, 10);

        assert_eq!(
            taken
                .iter()
                .map(|hit| hit.text.as_str())
                .collect::<Vec<_>>(),
            ["aaaa ", "cccc cc"]
        );
    }

    #[test]
    fn apply_scores_sorts_desc_stable() {
        assert_eq!(
            apply_scores(vec!['a', 'b', 'c'], &[0.1, 0.9, 0.1]),
            vec!['b', 'a', 'c']
        );
    }

    #[test]
    fn apply_scores_nan_last() {
        assert_eq!(
            apply_scores(vec!['a', 'b', 'c'], &[f32::NAN, 2.0, 1.0]),
            vec!['b', 'c', 'a']
        );
    }

    #[test]
    fn apply_scores_len_mismatch_returns_unchanged() {
        assert_eq!(
            apply_scores(vec!['a', 'b', 'c'], &[0.1]),
            vec!['a', 'b', 'c']
        );
    }

    #[test]
    fn document_passages_in_ordinal_order() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        add_doc(
            &mut store,
            "https://example.com/ord",
            "Ordered",
            &["first", "second", "third"],
            42,
        );

        let doc = document_passages(&store, &Url::parse("https://example.com/ord").unwrap())
            .unwrap()
            .unwrap();

        assert_eq!(doc.title, "Ordered");
        assert_eq!(doc.fetched_at, 42);
        assert_eq!(doc.passages, ["first", "second", "third"]);
    }

    #[test]
    fn document_passages_unknown_url_none() {
        let store = seeded_store();

        let doc =
            document_passages(&store, &Url::parse("https://example.com/missing").unwrap()).unwrap();

        assert!(doc.is_none());
    }

    #[test]
    fn hits_for_docs_survives_stale_vectors() {
        use crate::semantic::codec::{DIMS, pack};

        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let url = "https://stale.example.com/a";
        let long = "y".repeat(400);
        add_doc(&mut store, url, "T", &["one", "two", long.as_str()], 1);
        let id = store
            .doc_by_url(&Url::parse(url).unwrap())
            .unwrap()
            .unwrap()
            .id;
        let basis = |i: usize| {
            let mut v = vec![0.0_f32; DIMS];
            v[i] = 1.0;
            v
        };
        store
            .put_doc_vectors(
                id,
                "m",
                &store.test_hash(id),
                &pack(&[basis(0), basis(1), basis(2)]),
            )
            .unwrap();
        // The document shrinks to one passage after embedding: the best index (2) is now past it.
        add_doc(&mut store, url, "T", &["only passage left"], 2);
        let got = hits_for_docs(
            &store,
            "m",
            &basis(2),
            &[(id, 0.9)],
            &LocalFilter::default(),
            &|_| false,
        )
        .unwrap();
        // The update dropped the stale vectors, so the old match is not served for the new text.
        assert!(got.is_empty());
        // Without a query vector the passage choice still copes with fewer passages.
        let got = hits_for_docs(
            &store,
            "m",
            &[],
            &[(id, 0.9)],
            &LocalFilter::default(),
            &|_| false,
        )
        .unwrap();
        assert_eq!(got[0].passage, "only passage left");
    }

    #[test]
    fn hits_for_docs_drops_a_match_made_from_other_content() {
        use crate::semantic::codec::{DIMS, pack};
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let url = "https://stale.example.com/b";
        add_doc(&mut store, url, "T", &["api v1 returns xml"], 1);
        let id = doc_id(&store, url);
        let mut v = vec![0.0_f32; DIMS];
        v[0] = 1.0;
        store
            .put_doc_vectors(
                id,
                "m",
                &store.test_hash(id),
                &pack(std::slice::from_ref(&v)),
            )
            .unwrap();
        let ask = |store: &Store| {
            hits_for_docs(
                store,
                "m",
                &v,
                &[(id, 0.9)],
                &LocalFilter::default(),
                &|_| false,
            )
            .unwrap()
        };
        assert_eq!(ask(&store).len(), 1);
        // The vectors describe other content than the stored text (any cause): no evidence.
        store
            .conn()
            .execute("UPDATE doc_vectors SET content_hash = 'older'", [])
            .unwrap();
        assert!(ask(&store).is_empty());
        // The keyword side still serves the document.
        assert_eq!(found(&store, "xml"), 1);
        // A row deleted between the scan and the lookup (a content update in between) is not
        // served either.
        store.conn().execute("DELETE FROM doc_vectors", []).unwrap();
        assert!(ask(&store).is_empty());
    }
}
