//! "More like this": pages similar to one page, from the local index and optionally the web.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::chunk::chunk;
use crate::cjk::is_cjk;
use crate::engine::{Engine, EngineError, Mode, SearchRequest};
use crate::filters::SearchFilters;
use crate::local::{self, LocalFilter, LocalHit};
use crate::merge::{Origin, SearchResult, rrf_merge};
use crate::provider::WebResult;
use crate::research::compare::STOPWORDS;
use crate::research::rank::tokenize;
use crate::semantic::codec::{MAX_PASSAGES_PER_DOC, mean_unit, mean_unit_packed};
use crate::semantic::embed::{SemanticError, passages_for_embedding};
use crate::store::Store;
use crate::urlnorm::{Url, canonicalize};

/// Terms of the local query, and of the web query.
const LOCAL_TERMS: usize = 12;
const WEB_TERMS: usize = 6;
/// Tokens whose document frequency is looked up (the most frequent ones in the page), so a long
/// page costs a bounded number of index queries.
const DF_CANDIDATES: usize = 30;
/// Time the document-frequency lookups may take in total (the store is locked meanwhile).
const DF_BUDGET: Duration = Duration::from_millis(150);
/// Passages embedded for a page that has no stored vectors: one worker batch.
const EMBED_PASSAGES: usize = 32;
/// Results per host.
const PER_HOST: usize = 3;

/// What to find. `limit` is clamped to 1..=50.
#[derive(Debug, Clone)]
pub struct SimilarRequest {
    pub url: String,
    pub limit: usize,
    pub include_web: bool,
    pub filters: SearchFilters,
}

impl Default for SimilarRequest {
    fn default() -> Self {
        SimilarRequest {
            url: String::new(),
            limit: 10,
            include_web: true,
            filters: SearchFilters::default(),
        }
    }
}

/// How the local pages were found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SimilarMethod {
    /// Nearest passage vectors to the mean vector of the page.
    Vector,
    /// The page's most distinctive words as a search.
    Terms,
}

/// Pages like the one asked about. Titles and snippets are untrusted page text.
#[derive(Debug, Serialize)]
pub struct Similar {
    pub url: Url,
    pub method: SimilarMethod,
    pub results: Vec<SearchResult>,
    pub notices: Vec<String>,
}

/// The page to compare against: an indexed document, or text fetched without storing it.
struct Source {
    url: Url,
    doc_id: Option<i64>,
    fetched_text: Option<String>,
}

impl Engine {
    /// Pages similar to `req.url`. A page that is not indexed is fetched first (the SSRF guard
    /// applies); it is stored only when `index` is true (a caller that may not grow the index
    /// passes false, and its text is then used for this call alone). The vector method runs when
    /// semantic search is active, else the term method; both drop the page itself and keep at
    /// most 3 results per host. `include_web` merges in a live search for the page's top terms
    /// that other indexed pages also contain (those terms are sent to the search provider).
    pub async fn find_similar(
        &self,
        req: &SimilarRequest,
        index: bool,
    ) -> Result<Similar, EngineError> {
        let limit = req.limit.clamp(1, 50);
        let filters = req.filters.clone().normalized()?;
        let asked = canonicalize(&req.url)?;
        let mut notices = Vec::new();
        let source = self.similar_source(&asked, index, &mut notices).await?;
        let now = self.clock.now();
        let filter = LocalFilter::from_filters(&filters, now);
        let prefs = Arc::new(self.prefs().await?);
        let depth = limit * 4 + 1;

        let mut method = SimilarMethod::Terms;
        let mut hits: Vec<LocalHit> = Vec::new();
        if self.semantic_active() {
            match self
                .similar_by_vector(&source, depth, &filter, &prefs)
                .await
            {
                Ok(Some(found)) => {
                    method = SimilarMethod::Vector;
                    hits = found;
                }
                Ok(None) => {
                    notices.push("page has no passages to embed; used the term method".to_owned())
                }
                Err(_) => notices.push("semantic search failed; used the term method".to_owned()),
            }
        }
        let terms = if method == SimilarMethod::Terms || req.include_web {
            self.similar_terms(&source, &prefs).await?
        } else {
            Vec::new()
        };
        // A word with df 1 in an indexed page occurs only in that page; for an unindexed page
        // only words with df >= 1 are known to the index at all.
        let min_df = if source.doc_id.is_some() { 2 } else { 1 };
        // Only words the index knows beyond this page: they feed both queries, so a name or id
        // that occurs only here never leaves the machine in the web query.
        let known: Vec<&str> = terms
            .iter()
            .filter(|(_, df)| *df >= min_df)
            .map(|(t, _)| t.as_str())
            .collect();
        if method == SimilarMethod::Terms {
            let query = known
                .iter()
                .take(LOCAL_TERMS)
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            let (filter, prefs) = (filter.clone(), Arc::clone(&prefs));
            hits = self
                .with_store(move |s| {
                    Ok(
                        local::candidates_any_term(s, &query, depth, &filter, &|host| {
                            prefs.is_blocked(host)
                        })?
                        .into_iter()
                        .map(|c| c.hit)
                        .collect(),
                    )
                })
                .await?;
        }

        let mut web = Vec::new();
        let mut provider = None;
        if req.include_web && !known.is_empty() {
            let query = known
                .iter()
                .take(WEB_TERMS)
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            match self
                .search(
                    SearchRequest::new(&query, Mode::Live, limit)
                        .with_filters(&req.filters)
                        .with_discovery(index)
                        .with_tracking(index),
                )
                .await
            {
                Ok(response) => {
                    notices.extend(response.notices);
                    // Local-origin answers (no provider configured) repeat the local half.
                    for r in response.results {
                        if let Origin::Live { provider: p } | Origin::Both { provider: p } =
                            r.origin
                        {
                            provider.get_or_insert(p);
                            web.push(WebResult {
                                url: r.url,
                                title: r.title,
                                snippet: r.snippet,
                                published: r.published_at,
                            });
                        }
                    }
                }
                Err(e) => notices.push(format!("web search: {}", e.public_message())),
            }
        }

        let own: HashSet<Url> = [&asked, &source.url]
            .into_iter()
            .map(|u| canonicalize(u.as_str()).unwrap_or_else(|_| u.clone()))
            .collect();
        let mut per_host: HashMap<String, usize> = HashMap::new();
        let results = rrf_merge(&hits, &web, provider, depth * 2)
            .into_iter()
            .filter(|r| !own.contains(&r.url))
            .filter(|r| {
                let seen = per_host
                    .entry(r.url.host_str().unwrap_or_default().to_owned())
                    .or_default();
                *seen += 1;
                *seen <= PER_HOST
            })
            .take(limit)
            .collect();
        Ok(Similar {
            url: source.url,
            method,
            results,
            notices,
        })
    }

    /// The indexed document for `asked`, else the fetched page (indexed only when `index`).
    async fn similar_source(
        &self,
        asked: &Url,
        index: bool,
        notices: &mut Vec<String>,
    ) -> Result<Source, EngineError> {
        let url = asked.clone();
        if let Some(doc) = self.with_store(move |s| s.doc_by_url(&url)).await? {
            return Ok(Source {
                url: doc.url,
                doc_id: Some(doc.id),
                fetched_text: None,
            });
        }
        let page = self.fetch_page(asked.as_str(), index).await?;
        let url = page.url.clone();
        if let Some(doc) = self.with_store(move |s| s.doc_by_url(&url)).await? {
            return Ok(Source {
                url: doc.url,
                doc_id: Some(doc.id),
                fetched_text: None,
            });
        }
        notices.push("page not indexed; compared by its fetched text only".to_owned());
        Ok(Source {
            url: page.url,
            doc_id: None,
            fetched_text: Some(page.markdown),
        })
    }

    /// `None` when the page has nothing to embed (no passages).
    async fn similar_by_vector(
        &self,
        source: &Source,
        depth: usize,
        filter: &LocalFilter,
        prefs: &Arc<crate::prefs::Prefs>,
    ) -> Result<Option<Vec<LocalHit>>, EngineError> {
        let embedder = self.embedder()?;
        let model = self.config.semantic.model.clone();
        let stored = match source.doc_id {
            Some(id) => {
                let model = model.clone();
                self.with_store(move |s| s.fresh_doc_vectors(id, &model))
                    .await?
            }
            None => None,
        };
        let query = match stored {
            Some(blob) => mean_unit_packed(&blob),
            None => {
                // Missing or stale vectors (or a page not stored): embed the first passages now,
                // within the query timeout. Nothing is stored; the backlog owns that.
                let passages = match (source.doc_id, &source.fetched_text) {
                    (_, Some(text)) => chunk(text),
                    (Some(id), None) => self
                        .with_store(move |s| passages_for_embedding(s, id))
                        .await?
                        .map(|(_, passages)| passages)
                        .unwrap_or_default(),
                    (None, None) => Vec::new(),
                };
                let passages: Vec<String> = passages
                    .into_iter()
                    .take(EMBED_PASSAGES.min(MAX_PASSAGES_PER_DOC))
                    .collect();
                if passages.is_empty() {
                    return Ok(None);
                }
                // The embedder's failure lock is held across the worker call, so the whole
                // wait is bounded here, not only the call itself.
                let wait = Duration::from_millis(self.config.semantic.timeout_ms);
                let vectors = tokio::time::timeout(wait, embedder.embed(&passages))
                    .await
                    .map_err(|_| SemanticError::Timeout)??;
                mean_unit(vectors)
            }
        };
        let Some(query) = query else {
            return Ok(None);
        };
        let (skip, prefs, filter) = (source.doc_id, Arc::clone(prefs), filter.clone());
        let found = self
            .with_store(move |s| {
                let blocked = |h: &str| prefs.is_blocked(h);
                // Hidden pages near the source must not use up the depth: ask for that many
                // more neighbours and drop them.
                let hidden = if prefs.hides_anything() {
                    local::hidden_doc_ids(s, &blocked)?
                } else {
                    HashSet::new()
                };
                let mut ids = s.vector_search_in(
                    &model,
                    &query,
                    depth.saturating_add(hidden.len()),
                    skip,
                    &filter.scan_filter(),
                )?;
                ids.retain(|(id, _)| !hidden.contains(id));
                ids.truncate(depth);
                local::hits_for_docs(s, &model, &query, &ids, &filter, &blocked)
            })
            .await?;
        Ok(Some(found.into_iter().map(|c| c.hit).collect()))
    }

    /// The page's terms, most distinctive first, with each term's document frequency in the
    /// index: term frequency times `ln((N + 1) / df)`, over words of three or more characters
    /// (any CJK character) that are not stop words.
    /// The frequency leaves out documents on hidden hosts (as search does), so which words count
    /// as known says nothing about the text of hidden pages.
    async fn similar_terms(
        &self,
        source: &Source,
        prefs: &Arc<crate::prefs::Prefs>,
    ) -> Result<Vec<(String, u64)>, EngineError> {
        let (url, text) = (source.url.clone(), source.fetched_text.clone());
        let prefs = Arc::clone(prefs);
        self.with_store(move |s| {
            let text = match text {
                Some(text) => text,
                None => local::document_passages(s, &url)?
                    .map(|d| {
                        let kept = d.passages.into_iter().take(MAX_PASSAGES_PER_DOC);
                        kept.collect::<Vec<_>>().join("\n")
                    })
                    .unwrap_or_default(),
            };
            let blocked = |h: &str| prefs.is_blocked(h);
            let hidden = prefs
                .hides_anything()
                .then_some(&blocked as &dyn Fn(&str) -> bool);
            ranked_terms(s, &text, DF_BUDGET, hidden)
        })
        .await
    }
}

fn ranked_terms(
    store: &Store,
    text: &str,
    budget: Duration,
    blocked: Option<&dyn Fn(&str) -> bool>,
) -> Result<Vec<(String, u64)>, crate::store::StoreError> {
    let mut tf: HashMap<String, u32> = HashMap::new();
    for token in tokenize(text) {
        if (token.chars().count() >= 3 || token.chars().any(is_cjk))
            && !STOPWORDS.contains(&token.as_str())
        {
            *tf.entry(token).or_default() += 1;
        }
    }
    // shortcut: df is looked up for the DF_CANDIDATES most frequent words only, and for as long as
    // `budget` allows (at least one word); a rare word of a very long page can be missed.
    let mut tokens: Vec<(String, u32)> = tf.into_iter().collect();
    tokens.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    tokens.truncate(DF_CANDIDATES);
    let docs: i64 = store
        .conn()
        .query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
    let n = docs.max(0) as f64 + 1.0;
    let mut scored = Vec::with_capacity(tokens.len());
    let started = Instant::now();
    for (token, tf) in tokens {
        let df = local::count_matches(store, &token, blocked)?;
        let weight = f64::from(tf) * (n / df.max(1) as f64).ln();
        scored.push((weight, token, df));
        if started.elapsed() > budget {
            break;
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(scored.into_iter().map(|(_, t, df)| (t, df)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_words_skip_the_length_minimum_and_stop_words_go() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let terms = ranked_terms(&store, "東京 東京 the of an tokyo", DF_BUDGET, None).unwrap();
        let words: Vec<&str> = terms.iter().map(|(t, _)| t.as_str()).collect();
        assert!(words.contains(&"東") && words.contains(&"京"), "{words:?}");
        assert!(words.contains(&"tokyo"), "{words:?}");
        assert!(
            !words.contains(&"the") && !words.contains(&"an"),
            "{words:?}"
        );
    }

    #[test]
    fn df_lookups_stop_when_the_budget_is_spent() {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let text = "alpha alpha alpha beta beta gamma delta";
        let all = ranked_terms(&store, text, Duration::from_secs(60), None).unwrap();
        assert_eq!(all.len(), 4);
        // Nothing left to spend: the first word is still scored, the rest are not.
        let cut = ranked_terms(&store, text, Duration::ZERO, None).unwrap();
        assert_eq!(cut.len(), 1);
        assert_eq!(cut[0].0, "alpha");
    }
}
