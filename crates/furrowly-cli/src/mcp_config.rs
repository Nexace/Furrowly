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

/// Writes `contents` to `path`: the original (if any) is backed up first with
/// its permissions, then the new text is written to a temp file in the same
/// directory (original permissions) and renamed over the target.
fn save(path: &Path, old: Option<&str>, contents: &str) -> anyhow::Result<()> {
    // Do not replace a symlink with a regular file.
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let perms = std::fs::metadata(path).ok().map(|m| m.permissions());
    if let Some(old) = old {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let mut attempt = 0;
        let mut backup = loop {
            let mut name = path.as_os_str().to_os_string();
            name.push(format!(".furrowly-backup-{timestamp}"));
            if attempt > 0 {
                name.push(format!("-{attempt}"));
            }
            match create_private(&PathBuf::from(name), perms.as_ref()) {
                Err(e)
                    if attempt < 100
                        && e.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) =>
                {
                    attempt += 1;
                }
                other => break other?,
            }
        };
        backup.write_all(old.as_bytes())?;
        backup.sync_all()?;
    } else if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".furrowly-tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    let result = (|| -> anyhow::Result<()> {
        let mut file = create_private(&tmp, perms.as_ref())?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Creates a new file that is never more permissive than `perms` (0600 when
/// the original is unknown) from the moment it exists.
fn create_private(
    path: &Path,
    perms: Option<&std::fs::Permissions>,
) -> anyhow::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(perms.map_or(0o600, PermissionsExt::mode) & 0o777);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    if let Some(perms) = perms {
        // The umask may have cleared bits the original had.
        file.set_permissions(perms.clone())?;
    }
    #[cfg(not(unix))]
    let _ = perms;
    Ok(file)
}

fn read(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Line diff of a single contiguous change (common prefix and suffix trimmed).
fn line_diff(old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let mut start = 0;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let mut end = 0;
    while end < a.len() - start
        && end < b.len() - start
        && a[a.len() - 1 - end] == b[b.len() - 1 - end]
    {
        end += 1;
    }
    let mut out = String::new();
    for line in &a[start..a.len() - end] {
        out.push_str(&format!("- {line}\n"));
    }
    for line in &b[start..b.len() - end] {
        out.push_str(&format!("+ {line}\n"));
    }
    if out.is_empty() {
        "(no changes)\n".into()
    } else {
        out
    }
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// End (exclusive) of the JSON value starting at `i` (text already validated).
fn skip_value(b: &[u8], mut i: usize) -> usize {
    match b[i] {
        b'"' => {
            i += 1;
            while b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i + 1
        }
        b'{' | b'[' => {
            let mut depth = 0;
            loop {
                match b[i] {
                    b'"' => {
                        i = skip_value(b, i);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return i + 1;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        _ => {
            while i < b.len() && !matches!(b[i], b',' | b'}' | b']') && !b[i].is_ascii_whitespace()
            {
                i += 1;
            }
            i
        }
    }
}

/// Members of the object whose `{` is at `open`: (key, value_start, value_end),
/// plus the index of the closing `}`.
fn members(text: &str, open: usize) -> (Vec<(String, usize, usize)>, usize) {
    let b = text.as_bytes();
    let mut i = open + 1;
    let mut out = Vec::new();
    loop {
        i = skip_ws(b, i);
        if b[i] == b'}' {
            return (out, i);
        }
        let key_end = skip_value(b, i);
        let key = serde_json::from_str::<String>(&text[i..key_end]).unwrap_or_default();
        i = skip_ws(b, key_end) + 1;
        i = skip_ws(b, i);
        let end = skip_value(b, i);
        out.push((key, i, end));
        i = skip_ws(b, end);
        if b[i] == b',' {
            i += 1;
        }
    }
}

/// Inserts `"key": value` as the last member of the object at `open`, keeping
/// the existing text, key order and indentation intact.
fn insert_member(text: &str, open: usize, key: &str, value: &Value) -> anyhow::Result<String> {
    let (found, close) = members(text, open);
    let line_start = |at: usize| text[..at].rfind('\n').map_or(0, |n| n + 1);
    let indent_of = |at: usize| -> String {
        text[line_start(at)..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect()
    };
    let multiline = text[open..close].contains('\n');
    let key = serde_json::to_string(key)?;
    let (member, insert_at, lead) = if multiline {
        let base = found
            .last()
            .map_or_else(|| format!("{}  ", indent_of(close)), |m| indent_of(m.1));
        let pretty = serde_json::to_string_pretty(value)?.replace('\n', &format!("\n{base}"));
        let member = format!("{base}{key}: {pretty}");
        match found.last() {
            Some(last) => (member, last.2, ",\n"),
            None => (member, open + 1, "\n"),
        }
    } else {
        let member = format!("{key}: {}", serde_json::to_string(value)?);
        match found.last() {
            Some(last) => (member, last.2, ", "),
            None => (member, open + 1, ""),
        }
    };
    let mut out = String::with_capacity(text.len() + member.len() + 8);
    out.push_str(&text[..insert_at]);
    out.push_str(lead);
    out.push_str(&member);
    if found.is_empty() && multiline {
        out.push('\n');
        out.push_str(&indent_of(close));
        // Drop the whitespace that sat between `{` and `}`.
        out.push_str(&text[close..]);
    } else {
        out.push_str(&text[insert_at..]);
    }
    Ok(out)
}

fn configure_json(path: &Path, key: &str, proposed: &Value, apply: bool) -> anyhow::Result<String> {
    let old = read(path)?;
    let root: Value = match &old {
        Some(s) => serde_json::from_str(s).map_err(|e| {
            misuse(format!(
                "invalid JSON in {} (comments are not supported): {e}",
                path.display()
            ))
        })?,
        None => json!({}),
    };
    let root_obj = root
        .as_object()
        .ok_or_else(|| misuse("client config must be an object"))?;
    let servers = match root_obj.get(key) {
        None => None,
        Some(v) => Some(
            v.as_object()
                .ok_or_else(|| misuse(format!("{key} must be an object")))?,
        ),
    };
    let current = servers.and_then(|s| s.get("furrowly"));
    if let Some(existing) = current {
        if existing == proposed {
            return Ok("already configured".into());
        }
        if apply {
            return Err(misuse(
                "existing furrowly entry differs; refusing to overwrite",
            ));
        }
        return Ok(format!(
            "existing furrowly entry differs; --apply would refuse to overwrite it\ncurrent:\n{}\nproposed:\n{}",
            serde_json::to_string_pretty(existing)?,
            serde_json::to_string_pretty(proposed)?
        ));
    }
    let text = old.clone().unwrap_or_else(|| "{}\n".to_owned());
    let root_open = skip_ws(text.as_bytes(), 0);
    let updated = match members(&text, root_open).0.iter().rfind(|m| m.0 == key) {
        Some(m) if current.is_none() => {
            if text.as_bytes().get(m.1) != Some(&b'{') {
                return Err(misuse(format!("{key} must be an object")));
            }
            insert_member(&text, m.1, "furrowly", proposed)?
        }
        Some(_) => text.clone(),
        None => insert_member(&text, root_open, key, &json!({ "furrowly": proposed }))?,
    };
    let mut updated = updated;
    if old.is_none() {
        updated = serde_json::to_string_pretty(&json!({ key: { "furrowly": proposed } }))? + "\n";
    }
    serde_json::from_str::<Value>(&updated)
        .map_err(|_| misuse("updated client config is not valid JSON"))?;
    let preview = format!(
        "{}\nThe file keeps its existing content, key order and formatting.\n{}",
        serde_json::to_string_pretty(proposed)?,
        line_diff(&text, &updated)
    );
    if !apply {
        return Ok(preview);
    }
    save(path, old.as_deref(), &updated)?;
    Ok(preview)
}

/// Whether the TOML `text` defines `mcp_servers.furrowly` in any form: a table header, a
/// dotted key (also under a `[mcp_servers]` header), or a member of an inline
/// `mcp_servers = { .. }` table. Quotes are ignored; a doubtful line counts as a definition,
/// since the answer only decides whether `--apply` refuses.
fn codex_defines_furrowly(text: &str) -> bool {
    const OURS: &str = "mcp_servers.furrowly";
    let ours = |path: &str| {
        path.strip_prefix(OURS)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    let mut table = String::new();
    text.lines().any(|line| {
        let l: String = line
            .trim()
            .chars()
            .filter(|c| !matches!(c, '"' | '\'' | ' ' | '\t'))
            .collect();
        if l.starts_with('#') {
            return false;
        }
        if let Some(header) = l.strip_prefix('[') {
            let header = header.trim_start_matches('[');
            table = header.split(']').next().unwrap_or_default().to_owned();
            return ours(&table);
        }
        let Some((key, value)) = l.split_once('=') else {
            return false;
        };
        let path = if table.is_empty() {
            key.to_owned()
        } else {
            format!("{table}.{key}")
        };
        ours(&path) || (path == "mcp_servers" && inline_has_furrowly(value))
    })
}

/// Whether the file sets `mcp_servers` as an inline table (`mcp_servers = { .. }`) at the top
/// level: a `[mcp_servers.furrowly]` table appended after it would be invalid TOML.
fn codex_inline_servers(text: &str) -> bool {
    let mut in_table = false;
    text.lines().any(|line| {
        let l = line.trim();
        if l.starts_with('[') {
            in_table = true;
            return false;
        }
        !in_table
            && l.split_once('=').is_some_and(|(key, value)| {
                key.trim().trim_matches(['"', '\'']) == "mcp_servers"
                    && value.trim_start().starts_with('{')
            })
    })
}

/// Whether the inline table `value` (spaces and quotes removed) has a top-level `furrowly`
/// key, as `furrowly = ..` or `furrowly.x = ..`.
fn inline_has_furrowly(value: &str) -> bool {
    let mut depth = 0_u32;
    let mut at_key = false;
    for (i, c) in value.char_indices() {
        match c {
            '{' | '[' => {
                depth += 1;
                at_key = depth == 1 && c == '{';
                continue;
            }
            '}' | ']' => depth = depth.saturating_sub(1),
            ',' => {
                at_key = depth == 1;
                continue;
            }
            _ => {}
        }
        if at_key
            && value[i..]
                .strip_prefix("furrowly")
                .is_some_and(|rest| rest.starts_with(['=', '.']))
        {
            return true;
        }
        at_key = false;
    }
    false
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
    if let Some(existing) = current
        && existing == block
    {
        return Ok("already configured".into());
    }
    let unmanaged = current.is_none() && codex_defines_furrowly(text);
    let inline = current.is_none() && codex_inline_servers(text);
    if !apply {
        if inline {
            return Ok(format!(
                "mcp_servers is an inline table; --apply would refuse (TOML cannot extend it from outside)\nadd this by hand inside the braces or convert it to [mcp_servers.<name>] tables:\n{block}"
            ));
        }
        if let Some(existing) = current {
            return Ok(format!(
                "existing furrowly block differs; --apply would refuse to overwrite it\ncurrent:\n{existing}\nproposed:\n{block}"
            ));
        }
        if unmanaged {
            return Ok(format!(
                "existing furrowly entry is not managed; --apply would refuse to overwrite it\nproposed:\n{block}"
            ));
        }
    }
    let separator = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let updated = format!("{text}{separator}{block}\n");
    let preview = format!("{block}\n{}", line_diff(text, &updated));
    if !apply {
        return Ok(preview);
    }
    if inline {
        return Err(misuse(
            "mcp_servers is an inline table in this file; refusing to append a [mcp_servers.furrowly] table that would make it invalid TOML",
        ));
    }
    if current.is_some() {
        return Err(misuse(
            "existing furrowly block differs; refusing to overwrite",
        ));
    }
    if unmanaged {
        return Err(misuse(
            "existing furrowly entry is not managed; refusing to overwrite",
        ));
    }
    save(path, old.as_deref(), &updated)?;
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
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| misuse("HOME is not set"))?;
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

    #[test]
    fn json_preserves_order_and_formatting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let original = "{\n    \"zeta\": [1, 2],\n    \"mcpServers\": {\n        \"b\": {\"command\": \"b\"},\n        \"a\": {\n            \"command\": \"a\"\n        }\n    },\n    \"alpha\": null\n}\n";
        std::fs::write(&path, original).unwrap();
        let entry = json!({"command":"/bin/furrowly","args":["mcp"]});
        let preview = configure_json(&path, "mcpServers", &entry, true).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.starts_with("{\n    \"zeta\": [1, 2],\n    \"mcpServers\": {\n        \"b\"")
        );
        assert!(saved.ends_with("    },\n    \"alpha\": null\n}\n"));
        assert!(saved.find("\"a\"").unwrap() < saved.find("\"furrowly\"").unwrap());
        let parsed: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(parsed["mcpServers"]["furrowly"], entry);
        assert!(preview.contains("+         \"furrowly\""));
        assert!(!preview.contains("- "));
        // Missing key and empty object.
        std::fs::write(&path, "{\n  \"x\": 1\n}\n").unwrap();
        configure_json(&path, "mcpServers", &entry, true).unwrap();
        let parsed: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed["x"], 1);
        assert_eq!(parsed["mcpServers"]["furrowly"], entry);
        std::fs::write(&path, "{\"mcpServers\": {}}").unwrap();
        configure_json(&path, "mcpServers", &entry, true).unwrap();
        let parsed: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed["mcpServers"]["furrowly"], entry);
    }

    #[cfg(unix)]
    #[test]
    fn json_keeps_permissions_and_leaves_no_temp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        configure_json(&path, "mcpServers", &json!({"command":"x"}), true).unwrap();
        let mut count = 0;
        for e in std::fs::read_dir(dir.path()).unwrap().flatten() {
            let mode = e.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{:?}", e.file_name());
            assert!(!e.file_name().to_string_lossy().contains("tmp"));
            count += 1;
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn json_errors_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let entry = json!({"command":"x"});
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{ // jsonc\n}").unwrap();
        assert!(configure_json(&bad, "mcp", &entry, true).is_err());
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{ // jsonc\n}");
        std::fs::write(&bad, "[1]").unwrap();
        assert!(configure_json(&bad, "mcp", &entry, true).is_err());
        std::fs::write(&bad, "{\"mcp\": 3}").unwrap();
        assert!(configure_json(&bad, "mcp", &entry, true).is_err());
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{\"mcp\": 3}");
        let nested = dir.path().join("a/b/new.json");
        configure_json(&nested, "mcpServers", &entry, true).unwrap();
        let parsed: Value = serde_json::from_slice(&std::fs::read(&nested).unwrap()).unwrap();
        assert_eq!(parsed["mcpServers"]["furrowly"], entry);
    }

    #[test]
    fn codex_unmanaged_subtable_and_marker_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for text in [
            "[mcp_servers.furrowly]\ncommand = \"x\"\n",
            "[mcp_servers.furrowly.env]\nA = \"1\"\n",
            "mcp_servers.furrowly.command = \"x\"\n",
            "[mcp_servers.\"furrowly\"]\n",
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(
                configure_codex(&path, "/bin/furrowly", true).is_err(),
                "{text}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        std::fs::write(&path, "# furrowly:begin\n").unwrap();
        assert!(configure_codex(&path, "/bin/furrowly", true).is_err());
        std::fs::write(&path, "# furrowly:end\n# furrowly:begin\n").unwrap();
        assert!(configure_codex(&path, "/bin/furrowly", true).is_err());
        // A similarly named server is not ours.
        std::fs::write(&path, "[mcp_servers.furrowly2]\n").unwrap();
        assert!(configure_codex(&path, "/bin/furrowly", true).is_ok());
    }

    #[test]
    fn codex_inline_table_forms_are_unmanaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for text in [
            "mcp_servers = { furrowly = { command = \"x\" } }\n",
            "mcp_servers = { other = { command = \"o\" }, \"furrowly\" = { command = \"x\" } }\n",
            "mcp_servers={furrowly.command=\"x\"}\n",
            "[mcp_servers]\nfurrowly = { command = \"x\" }\n",
            "[mcp_servers]\nother = 1\n\"furrowly\".command = \"x\"\n",
            // Another server in an inline table: appending a sub-table would break the file.
            "mcp_servers = { other = { command = \"o\" } }\n",
            "mcp_servers = { furrowly2 = { command = \"x\" } }\n",
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(
                configure_codex(&path, "/bin/furrowly", true).is_err(),
                "{text}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        // Not ours: another server, or `furrowly` under another table.
        for text in [
            "[mcp_servers]\nfurrowly2 = { command = \"x\" }\n",
            "[mcp_servers]\nother = 1\n[profile]\nfurrowly = 1\n",
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(
                configure_codex(&path, "/bin/furrowly", true).is_ok(),
                "{text}"
            );
        }
    }

    #[test]
    fn duplicate_top_level_key_is_edited_in_its_last_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        std::fs::write(&path, r#"{"mcpServers":1,"mcpServers":{}}"#).unwrap();
        let entry = json!({"command":"/bin/furrowly","args":["mcp"]});
        configure_json(&path, "mcpServers", &entry, true).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["mcpServers"]["furrowly"], entry);
    }

    #[test]
    fn dry_run_of_a_conflict_says_apply_would_refuse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let original = r#"{"mcpServers":{"furrowly":{"command":"other"}}}"#;
        std::fs::write(&path, original).unwrap();
        let entry = json!({"command":"/bin/furrowly","args":["mcp"]});
        let preview = configure_json(&path, "mcpServers", &entry, false).unwrap();
        assert!(!preview.contains("(no changes)"), "{preview}");
        assert!(preview.contains("--apply would refuse"), "{preview}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let toml = dir.path().join("config.toml");
        configure_codex(&toml, "/bin/other", true).unwrap();
        let saved = std::fs::read_to_string(&toml).unwrap();
        let preview = configure_codex(&toml, "/bin/furrowly", false).unwrap();
        assert!(preview.contains("--apply would refuse"), "{preview}");
        assert!(!preview.contains("+ # furrowly:begin"), "{preview}");
        assert_eq!(std::fs::read_to_string(&toml).unwrap(), saved);
        std::fs::write(&toml, "[mcp_servers.furrowly]\ncommand = \"x\"\n").unwrap();
        let preview = configure_codex(&toml, "/bin/furrowly", false).unwrap();
        assert!(preview.contains("--apply would refuse"), "{preview}");
    }
}
