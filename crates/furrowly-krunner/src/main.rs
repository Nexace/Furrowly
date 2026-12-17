//! KRunner D-Bus runner: local Furrowly search results in KRunner.

mod matches;

use std::path::PathBuf;

use furrowly_api::Client;
use zbus::connection;

use crate::matches::{RemoteMatch, match_query, web_url};

struct Runner {
    client: Client,
}

#[zbus::interface(name = "org.kde.krunner1")]
impl Runner {
    async fn actions(&self) -> Vec<(String, String, String)> {
        Vec::new()
    }

    async fn match_(&self, query: String) -> Vec<RemoteMatch> {
        match_query(&self.client, &query).await
    }

    async fn run(&self, match_id: String, action_id: String) {
        // KRunner's only action is opening the match.
        let _ = action_id;
        if let Some(url) = web_url(&match_id) {
            tokio::spawn(async move {
                let _ = tokio::process::Command::new("xdg-open")
                    .arg(url.as_str())
                    .status()
                    .await;
            });
        }
    }
}

#[tokio::main]
async fn main() -> zbus::Result<()> {
    if !cfg!(target_os = "linux") {
        eprintln!("furrowly-krunner runs on Linux only");
        std::process::exit(1);
    }

    let runner = Runner {
        client: Client::new(
            data_dir(),
            concat!("furrowly-krunner/", env!("CARGO_PKG_VERSION")),
        ),
    };
    let _connection = connection::Builder::session()?
        .name("dev.furrowly.KRunner")?
        .serve_at("/runner", runner)?
        .build()
        .await?;

    std::future::pending::<()>().await;
    Ok(())
}

/// Matches the core's own default: `FURROWLY_DATA_DIR`, else the platform data directory.
fn data_dir() -> PathBuf {
    std::env::var_os("FURROWLY_DATA_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            directories::ProjectDirs::from("dev", "furrowly", "furrowly")
                .map(|dirs| dirs.data_dir().to_path_buf())
        })
        .unwrap_or_else(|| PathBuf::from(".furrowly"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::object_server::Interface;

    #[test]
    fn exposes_the_krunner_interface() {
        let runner = Runner {
            client: Client::new(std::env::temp_dir(), "krunner-test/0"),
        };
        let mut xml = String::new();
        Interface::introspect_to_writer(&runner, &mut xml, 0);
        assert!(xml.contains("<interface name=\"org.kde.krunner1\">"));
        assert!(xml.contains("<method name=\"Actions\">"));
        assert!(xml.contains("<method name=\"Match\">"));
        assert!(xml.contains("<method name=\"Run\">"));
        assert!(xml.contains("type=\"a(sssida{sv})\""));
    }
}
