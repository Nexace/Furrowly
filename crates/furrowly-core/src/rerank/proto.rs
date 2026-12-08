//! Rerank request/response messages.
//!
//! A message travels as a [`crate::worker::proto`] frame header with an empty payload.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Largest number of documents accepted in one score request.
pub const MAX_DOCS: usize = 64;
/// Largest document length accepted, in characters.
pub const MAX_DOC_CHARS: usize = 4000;
/// Largest query length accepted, in characters.
pub const MAX_QUERY_CHARS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RerankRequest {
    Score {
        query: String,
        docs: Vec<String>,
    },
    /// Sentence embeddings (worker started with `--task embed`); at most [`MAX_DOCS`] texts.
    Embed {
        texts: Vec<String>,
    },
    Stats,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RerankResponse {
    Scores {
        scores: Vec<f32>,
    },
    /// One unit vector of `dims` floats per text, in request order.
    Vectors {
        dims: usize,
        vectors: Vec<Vec<f32>>,
    },
    Stats {
        pid: u32,
        rss_bytes: u64,
        peak_rss_bytes: Option<u64>,
        model_load_ms: u64,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("invalid rerank message: {0}")]
    Json(#[from] serde_json::Error),
}

/// Serialise one message.
pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    serde_json::to_vec(msg).expect("rerank messages serialise")
}

/// Parse one message.
pub fn decode<T: DeserializeOwned>(frame: &[u8]) -> Result<T, ProtoError> {
    Ok(serde_json::from_slice(frame)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_json_shape() {
        let r = RerankRequest::Score {
            query: "q".into(),
            docs: vec!["a".into()],
        };
        assert_eq!(
            String::from_utf8(encode(&r)).unwrap(),
            r#"{"op":"score","query":"q","docs":["a"]}"#
        );
        assert_eq!(
            String::from_utf8(encode(&RerankRequest::Shutdown)).unwrap(),
            r#"{"op":"shutdown"}"#
        );
        assert_eq!(
            decode::<RerankResponse>(br#"{"kind":"scores","scores":[1.0,0.0]}"#).unwrap(),
            RerankResponse::Scores {
                scores: vec![1.0, 0.0]
            }
        );
    }

    #[test]
    fn embed_json_shape() {
        let r = RerankRequest::Embed {
            texts: vec!["a".into(), "b".into()],
        };
        assert_eq!(
            String::from_utf8(encode(&r)).unwrap(),
            r#"{"op":"embed","texts":["a","b"]}"#
        );
        assert_eq!(decode::<RerankRequest>(&encode(&r)).unwrap(), r);
        assert_eq!(
            decode::<RerankResponse>(br#"{"kind":"vectors","dims":2,"vectors":[[1.0,0.0]]}"#)
                .unwrap(),
            RerankResponse::Vectors {
                dims: 2,
                vectors: vec![vec![1.0, 0.0]]
            }
        );
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(decode::<RerankResponse>(b"{nope").is_err());
    }
}
