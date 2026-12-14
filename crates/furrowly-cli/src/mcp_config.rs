use crate::UsageError;
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, ValueEnum)]
pub enum Client {
    Claude,
    Cursor,
    Opencode,
    Codex,
    Generic,
}

#[derive(Subcommand)]
pub enum McpAction {
    /// Preview or install a client configuration.
    Config {
        #[arg(long, value_enum)]
        client: Client,
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        config_path: Option<PathBuf>,
    },
}

fn misuse(message: impl Into<String>) -> anyhow::Error {
    UsageError(message.into()).into()
}

fn entry(client: Client, exe: &str) -> Value {
    if matches!(client, Client::Opencode) {
        json!({"type":"local","command":[exe,"mcp"]})
    } else {
        json!({"command":exe,"args":["mcp"]})
    }
}

fn save(path: &Path, old: Option<&str>, contents: &str) -> anyhow::Result<()> {
    if let Some(old) = old {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".furrowly-backup-{timestamp}"));
        let mut backup = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(PathBuf::from(name))?;
        backup.write_all(old.as_bytes())?;
    } else if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, contents)?;
    Ok(())
}

fn read(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn configure_json(path: &Path, key: &str, proposed: &Value, apply: bool) -> anyhow::Result<String> {
    let old = read(path)?;
    let mut root: Value = match &old {
        Some(s) => serde_json::from_str(s)
            .map_err(|e| misuse(format!("invalid JSON in {}: {e}", path.display())))?,
        None => json!({}),
    };
    let root = root
        .as_object_mut()
        .ok_or_else(|| misuse("client config must be an object"))?;
    let servers = root
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| misuse(format!("{key} must be an object")))?;
    let current = servers.get("furrowly");
    let preview = format!(
        "{}\n- {}\n+ {}",
        serde_json::to_string_pretty(proposed)?,
        current.map_or("null".to_owned(), |v| v.to_string()),
        proposed
    );
    if !apply {
        return Ok(preview);
    }
    if let Some(existing) = current {
        if existing == proposed {
            return Ok("already configured".into());
        }
        return Err(misuse(
            "existing furrowly entry differs; refusing to overwrite",
        ));
    }
    servers.insert("furrowly".into(), proposed.clone());
    save(
        path,
        old.as_deref(),
        &(serde_json::to_string_pretty(root)? + "\n"),
    )?;
    Ok(preview)
}

fn configure_codex(path: &Path, exe: &str, apply: bool) -> anyhow::Result<String> {
    let old = read(path)?;
    let text = old.as_deref().unwrap_or("");
    let block = format!(
        "# furrowly:begin\n[mcp_servers.furrowly]\ncommand = {}\nargs = [\"mcp\"]\n# furrowly:end",
        serde_json::to_string(exe)?
    );
    let begin = "# furrowly:begin";
    let end = "# furrowly:end";
    let current = match (text.matches(begin).count(), text.matches(end).count()) {
        (0, 0) => None,
        (1, 1) => {
            let start = text.find(begin).unwrap();
            let finish = text.find(end).unwrap();
            if finish < start {
                return Err(misuse("invalid furrowly markers"));
            }
            Some(&text[start..finish + end.len()])
        }
        _ => return Err(misuse("invalid furrowly markers")),
    };
    let preview = format!("{block}\n- {}\n+ {block}", current.unwrap_or("(none)"));
    if !apply {
        return Ok(preview);
    }
    if let Some(existing) = current {
        if existing == block {
            return Ok("already configured".into());
        }
        return Err(misuse(
            "existing furrowly block differs; refusing to overwrite",
        ));
    }
    if text
        .lines()
        .any(|line| line.trim_start().starts_with("[mcp_servers.furrowly]"))
    {
        return Err(misuse(
            "existing furrowly entry is not managed; refusing to overwrite",
        ));
    }
    let separator = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    save(path, old.as_deref(), &format!("{text}{separator}{block}\n"))?;
    Ok(preview)
}

pub fn run(action: &McpAction) -> anyhow::Result<()> {
    let McpAction::Config {
        client,
        apply,
        config_path,
        ..
    } = action;
    let exe = std::env::current_exe()?;
    let exe = exe
        .to_str()
        .ok_or_else(|| misuse("executable path is not UTF-8"))?;
    let value = entry(*client, exe);
    if matches!(client, Client::Generic) {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"furrowly":value}))?
        );
        return Ok(());
    }
    let path = if let Some(path) = config_path {
        path.clone()
    } else {
        let home = std::env::var_os("HOME").ok_or_else(|| misuse("HOME is not set"))?;
        PathBuf::from(home).join(match client {
            Client::Claude => ".claude.json",
            Client::Cursor => ".cursor/mcp.json",
            Client::Opencode => ".config/opencode/opencode.json",
            Client::Codex => ".codex/config.toml",
            Client::Generic => unreachable!(),
        })
    };
    let output = if matches!(client, Client::Codex) {
        configure_codex(&path, exe, *apply)?
    } else {
        configure_json(
            &path,
            if matches!(client, Client::Opencode) {
                "mcp"
            } else {
                "mcpServers"
            },
            &value,
            *apply,
        )?
    };
    println!("{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_dry_run_apply_backup_idempotence_and_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let original = r#"{"other":1,"mcpServers":{"other":{"command":"other"}}}"#;
        std::fs::write(&path, original).unwrap();
        let entry = json!({"command":"/bin/furrowly","args":["mcp"]});
        let preview = configure_json(&path, "mcpServers", &entry, false).unwrap();
        assert!(preview.contains("+ ") && preview.contains("furrowly"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        configure_json(&path, "mcpServers", &entry, true).unwrap();
        let updated: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(updated["other"], 1);
        assert_eq!(updated["mcpServers"]["other"], json!({"command":"other"}));
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains(".furrowly-backup-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            original
        );
        assert!(
            configure_json(&path, "mcpServers", &entry, true)
                .unwrap()
                .contains("already configured")
        );
        let saved = std::fs::read(&path).unwrap();
        assert!(
            configure_json(&path, "mcpServers", &json!({"command":"different"}), true).is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn opencode_shape_and_clap() {
        assert_eq!(
            entry(Client::Opencode, "/bin/furrowly"),
            json!({"type":"local","command":["/bin/furrowly","mcp"]})
        );
        use clap::Parser;
        assert!(crate::Cli::try_parse_from(["furrowly", "mcp"]).is_ok());
        assert!(
            crate::Cli::try_parse_from(["furrowly", "mcp", "config", "--client", "cursor"]).is_ok()
        );
    }

    #[test]
    fn codex_backup_and_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "other = true\n").unwrap();
        assert!(
            configure_codex(&path, "/bin/furrowly", false)
                .unwrap()
                .contains("# furrowly:begin")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "other = true\n");
        configure_codex(&path, "/bin/furrowly", true).unwrap();
        let saved = std::fs::read(&path).unwrap();
        assert!(
            configure_codex(&path, "/bin/furrowly", true)
                .unwrap()
                .contains("already configured")
        );
        assert!(configure_codex(&path, "/bin/other", true).is_err());
        assert_eq!(saved, std::fs::read(&path).unwrap());
    }
}
