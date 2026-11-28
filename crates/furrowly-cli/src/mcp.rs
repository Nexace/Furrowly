//! MCP server entry point. Task 14 replaces this stub with the real server.

use anyhow::bail;
use furrowly_core::engine::Engine;

pub async fn serve(_engine: Engine) -> anyhow::Result<()> {
    bail!("MCP server not implemented yet")
}
