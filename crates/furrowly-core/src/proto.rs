//! Stdio wire framing and model manifest seam for `furrowly-rerank`, `furrowly-testkit`,
//! and `furrowly __worker`.

pub use crate::models::{ModelFile, manifest};
pub use crate::rerank::proto::{
    MAX_DOC_CHARS, MAX_DOCS, MAX_QUERY_CHARS, RerankRequest, RerankResponse, decode, encode,
};
pub use crate::rerank::{Reranker, RerankerSpec};
pub use crate::worker::proto::{read_msg, write_msg};
pub use crate::worker::serve_stdio;
