//! The engine: hybrid search, robots-aware fetching and agent-fed indexing.

use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::chunk::chunk;
use crate::config::{Config, ConfigError};
use crate::extract::{Extracted, extract};
use crate::fetch::{FetchError, FetchLimits, Fetcher};
use crate::local::{self, PassageHit};
use crate::merge::{SearchResult, rrf_merge};
use crate::provider::{Provider, ProviderChain};
use crate::robots::RobotsCache;
use crate::store::{DocSource, IndexStatus, NewDocument, Store, StoreError};
use crate::urlnorm::{Url, UrlError, canonicalize};

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("fetch error: {0}")]
    Fetch(#[from] FetchError),
    #[error("invalid URL: {0}")]
    Url(#[from] UrlError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("background task failed: {0}")]
    Join(String),
    #[error("store lock poisoned")]
    Poisoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Hybrid,
    Live,
    Local,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub results: Vec<SearchResult>,
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum IndexOutcome {
    Indexed,
    Skipped(String),
    Disabled,
}

#[derive(Debug, Serialize)]
pub struct FetchOutput {
    pub url: Url,
    pub title: String,
    pub markdown: String,
    pub fetched_at: i64,
    pub indexed: IndexOutcome,
}

pub struct Engine {
    config: Config,
    fetcher: Fetcher,
    robots: RobotsCache,
    store: Arc<Mutex<Store>>,
    chain: ProviderChain,
}

impl Engine {
    pub async fn open(config: Config) -> Result<Engine, EngineError> {
        Self::open_with(config, FetchLimits::default(), None).await
    }

    /// `provider_base_override` replaces the DuckDuckGo base URL (tests).
    pub async fn open_with(
        config: Config,
        limits: FetchLimits,
        provider_base_override: Option<Url>,
    ) -> Result<Engine, EngineError> {
        let fetcher = Fetcher::new(limits)?;
        let providers = config
            .providers
            .iter()
            .map(|cfg| {
                let client = fetcher.client().clone();
                let interval = config.ddg_min_interval();
                let state_file = Some(config.data_dir.join("ddg_state.json"));
                match &provider_base_override {
                    Some(base) => Provider::from_config_with_ddg_base(
                        cfg,
                        client,
                        interval,
                        base.as_str(),
                        state_file,
                    ),
                    None => Provider::from_config(cfg, client, interval, state_file),
                }
            })
            .collect();
        let db_path = config.db_path();
        let store = join(tokio::task::spawn_blocking(move || {
            if let Some(dir) = db_path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            Ok::<_, EngineError>(Store::open(&db_path)?)
        }))
        .await??;
        Ok(Engine {
            config,
            fetcher,
            robots: RobotsCache::new(),
            store: Arc::new(Mutex::new(store)),
            chain: ProviderChain::new(providers),
        })
    }

    pub async fn search(
        &self,
        query: &str,
        mode: Mode,
        limit: usize,
    ) -> Result<SearchResponse, EngineError> {
        let local = async {
            if mode == Mode::Live {
                return Ok(Vec::new());
            }
            let query = query.to_owned();
            self.with_store(move |store| local::search_docs(store, &query, limit))
                .await
        };
        let live = async {
            if mode == Mode::Local {
                return None;
            }
            Some(self.chain.search(query, limit).await)
        };
        let (local, live) = tokio::join!(local, live);
        let mut notices = Vec::new();
        let local = local.unwrap_or_else(|err| {
            notices.push(format!("local index: {err}"));
            Vec::new()
        });
        let (web, provider) = match live {
            Some(chain) => {
                notices.extend(
                    chain
                        .errors
                        .iter()
                        .map(|(name, err)| format!("{}: {err}", display_name(name))),
                );
                (chain.results, chain.provider)
            }
            None => (Vec::new(), None),
        };
        Ok(SearchResponse {
            results: rrf_merge(&local, &web, provider, limit),
            notices,
        })
    }

    /// Fetches a page for an agent and, when `index` is set, adds it to the index.
    pub async fn fetch_page(&self, url: &str, index: bool) -> Result<FetchOutput, EngineError> {
        let url = canonicalize(url)?;
        let mut allowed = index && self.robots.allowed(&self.fetcher, &url).await;
        let page = self.fetcher.fetch(&url).await?;
        let final_url = canonicalize(page.final_url.as_str())?;
        // A redirect can land on a path or origin robots.txt forbids.
        if allowed && final_url != url {
            allowed = self.robots.allowed(&self.fetcher, &final_url).await;
        }
        let extracted = extract_blocking(page.body, page.final_url).await?;
        let indexed = if !index {
            IndexOutcome::Disabled
        } else if !allowed {
            IndexOutcome::Skipped("robots.txt".into())
        } else {
            // The page downloaded fine; a store failure must not lose it.
            self.store_page(
                &final_url,
                &extracted,
                page.fetched_at,
                DocSource::AgentFetch,
            )
            .await
            .unwrap_or_else(|err| IndexOutcome::Skipped(format!("index error: {err}")))
        };
        Ok(FetchOutput {
            url: final_url,
            title: extracted.title,
            markdown: extracted.markdown,
            fetched_at: page.fetched_at,
            indexed,
        })
    }

    /// Fetches and indexes a page on explicit request.
    pub async fn index_url(&self, url: &str) -> Result<IndexOutcome, EngineError> {
        let url = canonicalize(url)?;
        if !self.robots.allowed(&self.fetcher, &url).await {
            return Ok(IndexOutcome::Skipped("robots.txt".into()));
        }
        let page = self.fetcher.fetch(&url).await?;
        let final_url = canonicalize(page.final_url.as_str())?;
        if final_url != url && !self.robots.allowed(&self.fetcher, &final_url).await {
            return Ok(IndexOutcome::Skipped("robots.txt".into()));
        }
        let extracted = extract_blocking(page.body, page.final_url).await?;
        self.store_page(&final_url, &extracted, page.fetched_at, DocSource::Explicit)
            .await
    }

    pub async fn search_passages(
        &self,
        query: &str,
        token_budget: usize,
        max_passages: usize,
    ) -> Result<Vec<PassageHit>, EngineError> {
        let query = query.to_owned();
        self.with_store(move |store| {
            local::search_passages(store, &query, token_budget, max_passages)
        })
        .await
    }

    pub async fn status(&self) -> Result<IndexStatus, EngineError> {
        let budget = self.config.storage_budget_bytes;
        self.with_store(move |store| store.status(budget)).await
    }

    async fn store_page(
        &self,
        url: &Url,
        extracted: &Extracted,
        fetched_at: i64,
        source: DocSource,
    ) -> Result<IndexOutcome, EngineError> {
        if extracted.text.trim().is_empty() {
            return Ok(IndexOutcome::Skipped("no extractable text".into()));
        }
        let doc = NewDocument {
            url: url.clone(),
            title: extracted.title.clone(),
            markdown: extracted.markdown.clone(),
            text: extracted.text.clone(),
            passages: chunk(&extracted.text),
            fetched_at,
            source,
        };
        let budget = self.config.storage_budget_bytes;
        self.with_store(move |store| {
            store.upsert(&doc)?;
            store.enforce_budget(budget)?;
            Ok(())
        })
        .await?;
        Ok(IndexOutcome::Indexed)
    }

    /// Runs `f` on a blocking thread with the store locked.
    async fn with_store<T, F>(&self, f: F) -> Result<T, EngineError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> Result<T, StoreError> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        join(tokio::task::spawn_blocking(move || {
            let mut guard = store.lock().map_err(|_| EngineError::Poisoned)?;
            Ok(f(&mut guard)?)
        }))
        .await?
    }
}

async fn join<T>(handle: tokio::task::JoinHandle<T>) -> Result<T, EngineError> {
    handle.await.map_err(|e| EngineError::Join(e.to_string()))
}

async fn extract_blocking(body: String, base: Url) -> Result<Extracted, EngineError> {
    join(tokio::task::spawn_blocking(move || extract(&body, &base))).await
}

fn display_name(provider: &str) -> &str {
    match provider {
        "duckduckgo" => "DuckDuckGo",
        "searxng" => "SearXNG",
        "brave" => "Brave",
        "tavily" => "Tavily",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn store_failure_still_returns_the_fetched_page() {
        let site = MockServer::start().await;
        let body = "<html><head><title>T</title></head><body><article><p>Some readable text \
                    about ownership and borrowing that is long enough to extract.</p></article>\
                    </body></html>";
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/html"))
            .mount(&site)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let limits = FetchLimits {
            allow_private: true,
            ..FetchLimits::default()
        };
        let engine = Engine::open_with(config, limits, None).await.unwrap();
        engine
            .store
            .lock()
            .unwrap()
            .conn()
            .execute_batch("DROP TABLE passages")
            .unwrap();

        let out = engine.fetch_page(&site.uri(), true).await.unwrap();
        assert!(
            matches!(out.indexed, IndexOutcome::Skipped(ref m) if m.starts_with("index error"))
        );
        assert!(out.markdown.contains("ownership"));
    }
}
