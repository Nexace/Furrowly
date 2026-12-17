//! `furrowly similar <url>`: pages like one page, from the local index and (unless `--local`)
//! the web.

use anyhow::Result;
use furrowly_core::engine::{Engine, EngineError};
use furrowly_core::semantic::similar::{SimilarMethod, SimilarRequest};

use crate::UsageError;
use crate::manage::clean;
use crate::web_cmd::origin_label;

pub async fn similar(engine: &Engine, url: &str, limit: usize, local: bool) -> Result<()> {
    let request = SimilarRequest {
        url: url.to_owned(),
        limit,
        include_web: !local,
        ..SimilarRequest::default()
    };
    // A local run may index the page it fetches.
    let found = engine
        .find_similar(&request, true)
        .await
        .map_err(|error| match error {
            EngineError::Url(_) | EngineError::InvalidFilter(_) => {
                anyhow::Error::from(UsageError(error.to_string()))
            }
            other => other.into(),
        })?;
    for notice in &found.notices {
        eprintln!("notice: {}", clean(notice));
    }
    let method = match found.method {
        SimilarMethod::Vector => "vector",
        SimilarMethod::Terms => "terms",
    };
    println!(
        "Similar to {} (method: {method})",
        clean(found.url.as_str())
    );
    if found.results.is_empty() {
        println!("No results");
    }
    for result in &found.results {
        println!();
        println!("{}", clean(&result.title));
        println!("{}", clean(result.url.as_str()));
        println!("{}", origin_label(result));
        println!("{}", clean(&result.snippet));
    }
    Ok(())
}
