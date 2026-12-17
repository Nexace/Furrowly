//! Structured-data layers. All inputs are untrusted.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

pub mod extract;
pub mod jschema;
pub mod jsonld;
pub mod llm;
pub mod mapping;
pub mod microdata;
pub mod tables;

pub use jsonld::{read_jsonld, read_opengraph};

pub const MAX_STRUCTURED_ITEMS: usize = 200;
pub const MAX_JSONLD_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    #[serde(rename = "json-ld")]
    JsonLd,
    Microdata,
    Rdfa,
    OpenGraph,
    Table,
    Selector,
    Llm,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructuredItem {
    pub layer: Layer,
    pub types: Vec<String>,
    pub props: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    pub field: String,
    pub layer: Layer,
    pub url: Url,
    pub path: Option<String>,
    pub grounded: Option<bool>,
}
