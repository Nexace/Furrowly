//! Core library for Furrowly.
//!
//! External interface (6 modules, narrowed from 59):
//! - [`config`]: static configuration types and loaders.
//! - [`engine`]: [`Engine`] orchestration facade, options, errors, and background runner handles.
//! - [`tools`]: shared agent-tool dispatch interface (MCP, HTTP, local API).
//! - [`proto`]: stdio wire framing and model manifest seam (`furrowly-rerank`, `furrowly-testkit`).
//! - [`types`]: DTOs, value types, and domain helpers shared by front ends.
//! - [`eval`]: hidden offline evaluation, benchmark, and integration-test seam.

pub mod config;
pub mod engine;
#[doc(hidden)]
pub mod eval;
pub mod proto;
pub mod tools;
pub mod types;

pub use config::Config;
pub use engine::{Engine, EngineError, EngineOptions};
pub use schema::MigrationProgress;
pub use store::{Store, StoreError};

pub(crate) mod answer;
pub(crate) mod archive;
pub(crate) mod backup;
pub(crate) mod browser;
pub(crate) mod budget;
pub(crate) mod chunk;
pub(crate) mod cjk;
pub(crate) mod crawler;
pub(crate) mod dataset;
pub(crate) mod docs;
pub(crate) mod doctor;
pub(crate) mod engine_ops;
pub(crate) mod evict;
pub(crate) mod extract;
pub(crate) mod feedback;
pub(crate) mod feeds;
pub(crate) mod fetch;
pub(crate) mod filters;
pub(crate) mod frontier;
pub(crate) mod governor;
pub(crate) mod graph;
pub(crate) mod imports;
pub(crate) mod jobs;
pub(crate) mod links;
pub(crate) mod local;
pub(crate) mod map;
pub(crate) mod merge;
pub(crate) mod models;
pub(crate) mod monitor;
pub(crate) mod notify;
pub(crate) mod observability;
pub(crate) mod office;
pub(crate) mod pack;
pub(crate) mod pdf;
pub(crate) mod poller;
pub(crate) mod power;
pub(crate) mod prefs;
pub(crate) mod provider;
pub(crate) mod quality;
pub(crate) mod render;
pub(crate) mod rerank;
pub(crate) mod research;
pub(crate) mod retry;
pub(crate) mod robots;
pub(crate) mod schedule;
mod schema;
pub(crate) mod scrape;
pub(crate) mod secrets;
pub(crate) mod semantic;
pub(crate) mod settings;
pub(crate) mod snapshots;
pub(crate) mod status;
pub(crate) mod store;
pub(crate) mod structured;
pub(crate) mod team;
pub(crate) mod urlnorm;
pub(crate) mod urlpolicy;
pub(crate) mod worker;
