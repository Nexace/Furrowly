//! API token: 32 random bytes, base64url without padding (43 chars), stored as
//! `api_token` in `credentials.toml` through the Phase 2 secrets path (0600).

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use furrowly_core::secrets::{SecretKey, SecretsError, load_api_token_with, save_secret};

/// `FURROWLY_API_TOKEN` wins; else the stored token; else a new one is generated and saved.
pub fn load_or_create_token(secrets: &Path) -> Result<String, SecretsError> {
    load_or_create_with(secrets, &|name| std::env::var(name).ok())
}

fn load_or_create_with(
    secrets: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, SecretsError> {
    match load_api_token_with(secrets, env)? {
        Some(t) => Ok(t),
        None => rotate_token(secrets),
    }
}

/// Generates and stores a new token, replacing the old one. (`FURROWLY_API_TOKEN`, if
/// set, still overrides the stored value on the next load.)
pub fn rotate_token(secrets: &Path) -> Result<String, SecretsError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| SecretsError::Io("random source unavailable".into()))?;
    let token = URL_SAFE_NO_PAD.encode(bytes);
    save_secret(secrets, SecretKey::ApiToken, &token)?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use furrowly_core::secrets::secrets_path;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn generates_once_then_reuses_and_rotates() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = secrets_path(dir.path());
        let a = load_or_create_with(&path, &no_env).unwrap();
        assert_eq!(a.len(), 43);
        assert_eq!(load_or_create_with(&path, &no_env).unwrap(), a);
        let b = rotate_token(&path).unwrap();
        assert_ne!(a, b);
        assert_eq!(load_or_create_with(&path, &no_env).unwrap(), b);
    }

    #[test]
    fn env_override_wins_and_nothing_is_written() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = secrets_path(dir.path());
        let env = |n: &str| (n == "FURROWLY_API_TOKEN").then(|| "from_env".to_string());
        assert_eq!(load_or_create_with(&path, &env).unwrap(), "from_env");
        assert!(!path.exists());
    }

    #[test]
    fn env_token_ignores_a_malformed_credentials_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = secrets_path(dir.path());
        std::fs::write(&path, "api_token = \"broken\ntoo = [").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let env = |n: &str| (n == "FURROWLY_API_TOKEN").then(|| "from_env".to_string());
        assert_eq!(load_or_create_with(&path, &env).unwrap(), "from_env");
        assert!(load_or_create_with(&path, &no_env).is_err());
    }
}
