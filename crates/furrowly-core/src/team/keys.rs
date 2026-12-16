//! Team API keys: `fwk_<id>_<secret>`, stored as the SHA-256 of the secret only.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::Scope;
use crate::store::{Store, StoreError};

const PREFIX: &[u8] = b"fwk_";
const ID_LEN: usize = 8;
const SECRET_LEN: usize = 43;
const KEY_LEN: usize = PREFIX.len() + ID_LEN + 1 + SECRET_LEN;
const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
const MAX_NAME_CHARS: usize = 64;
/// Tries at drawing an id that is not taken yet.
const ID_ATTEMPTS: u32 = 3;
/// `last_used_at` is written at most this often per key.
const LAST_USED_EVERY: u64 = 60;
/// Compared against when the id is unknown, so that path does the same work.
const DUMMY_HASH: [u8; 32] = [0; 32];

/// A newly created key. `key` is the only copy of the secret: show it once.
pub struct NewKey {
    pub id: String,
    pub key: String,
}

/// A stored key, without its secret or hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApiKeyInfo {
    pub id: String,
    pub name: String,
    pub scope: Scope,
    pub rate_per_min: Option<u32>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
    pub expires_at: Option<i64>,
}

impl ApiKeyInfo {
    /// True while the key can authenticate at `now`: not revoked and not past `expires_at`.
    pub fn is_live(&self, now: i64) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|e| e > now)
    }
}

const INFO_FIELDS: &str =
    "id, name, scopes, rate_per_min, created_at, last_used_at, revoked_at, expires_at";

fn row_to_info(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyInfo> {
    Ok(ApiKeyInfo {
        id: row.get(0)?,
        name: row.get(1)?,
        scope: row.get(2)?,
        rate_per_min: row.get(3)?,
        created_at: row.get(4)?,
        last_used_at: row.get(5)?,
        revoked_at: row.get(6)?,
        expires_at: row.get(7)?,
    })
}

/// Splits `fwk_<id>_<secret>` into id and secret; `None` unless the shape is exact.
fn parse(presented: &str) -> Option<(&str, &str)> {
    let b = presented.as_bytes();
    let id_end = PREFIX.len() + ID_LEN;
    let ok = b.len() == KEY_LEN
        && b.starts_with(PREFIX)
        && b[PREFIX.len()..id_end]
            .iter()
            .all(|c| matches!(c, b'a'..=b'z' | b'2'..=b'7'))
        && b[id_end] == b'_'
        && b[id_end + 1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'));
    // All ASCII past this point, so the byte offsets are char boundaries.
    ok.then(|| (&presented[PREFIX.len()..id_end], &presented[id_end + 1..]))
}

fn random<const N: usize>() -> Result<[u8; N], StoreError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| StoreError::Io(std::io::Error::other("no OS randomness")))?;
    Ok(bytes)
}

/// 5 random bytes as 8 lowercase base32 characters.
fn new_id() -> Result<String, StoreError> {
    let n = random::<5>()?
        .iter()
        .fold(0u64, |n, &b| (n << 8) | u64::from(b));
    Ok((0..ID_LEN)
        .rev()
        .map(|i| char::from(BASE32[((n >> (i * 5)) & 31) as usize]))
        .collect())
}

/// Printable ASCII only: no controls, bidi, zero-width or other format characters.
fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME_CHARS).contains(&name.len()) && name.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

impl Store {
    /// Creates a key; the returned `key` is never stored or shown again.
    pub fn create_api_key(
        &mut self,
        name: &str,
        scope: Scope,
        rate_per_min: Option<u32>,
        expires_at: Option<i64>,
        now: i64,
    ) -> Result<NewKey, StoreError> {
        if !valid_name(name) {
            return Err(StoreError::Invalid(format!(
                "key name must be 1-{MAX_NAME_CHARS} printable ASCII characters"
            )));
        }
        if expires_at.is_some_and(|e| e <= now) {
            return Err(StoreError::Invalid(
                "key expiry must be in the future".into(),
            ));
        }
        let secret = URL_SAFE_NO_PAD.encode(random::<32>()?);
        let hash = Sha256::digest(secret.as_bytes());
        let mut attempt = 1;
        loop {
            let id = new_id()?;
            match self.conn().execute(
                "INSERT INTO api_keys (id, name, key_hash, scopes, rate_per_min, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![id, name, hash.as_slice(), scope, rate_per_min, now, expires_at],
            ) {
                Ok(_) => {
                    let key = format!("fwk_{id}_{secret}");
                    return Ok(NewKey { id, key });
                }
                // A 40-bit id collision: draw another.
                Err(e)
                    if attempt < ID_ATTEMPTS
                        && e.sqlite_error_code()
                            == Some(rusqlite::ErrorCode::ConstraintViolation) =>
                {
                    attempt += 1;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The key's record if `presented` is a live key. Malformed input is refused before
    /// any database read; the hash comparison is constant-time.
    pub fn verify_api_key(
        &mut self,
        presented: &str,
        now: i64,
    ) -> Result<Option<ApiKeyInfo>, StoreError> {
        let Some((id, secret)) = parse(presented) else {
            return Ok(None);
        };
        let presented_hash = Sha256::digest(secret.as_bytes());
        let row = self
            .conn()
            .query_row(
                &format!("SELECT {INFO_FIELDS}, key_hash FROM api_keys WHERE id = ?1"),
                [id],
                |row| Ok((row_to_info(row)?, row.get::<_, Vec<u8>>(8)?)),
            )
            .optional()?;
        let (info, stored) = match row {
            Some((info, hash)) => (Some(info), hash),
            None => (None, DUMMY_HASH.to_vec()),
        };
        let matched: bool = presented_hash.as_slice().ct_eq(&stored).into();
        let Some(mut info) = info.filter(|i| matched && i.is_live(now)) else {
            return Ok(None);
        };
        if info
            .last_used_at
            .is_none_or(|t| t.abs_diff(now) >= LAST_USED_EVERY)
        {
            self.conn().execute(
                "UPDATE api_keys SET last_used_at = ?2 WHERE id = ?1",
                params![info.id, now],
            )?;
            info.last_used_at = Some(now);
        }
        Ok(Some(info))
    }

    /// Every key, oldest first, revoked ones included.
    pub fn list_api_keys(&self) -> Result<Vec<ApiKeyInfo>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {INFO_FIELDS} FROM api_keys ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map([], row_to_info)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Revokes the key and, in the same transaction, disables its monitors and cancels its
    /// active jobs (datasets included; pending items skipped, kept for `job_retention_secs`).
    /// `false` when there is no such live key.
    pub fn revoke_api_key(
        &mut self,
        id: &str,
        now: i64,
        job_retention_secs: i64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE api_keys SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
            params![id, now],
        )?;
        if changed > 0 {
            tear_down_work(&tx, id, now, job_retention_secs)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Applies the revoke teardown (monitors off, active jobs cancelled) to every key whose
    /// `expires_at` has passed at `now` and that still has work, and returns how many keys had
    /// some. The key row is left as it is: it reads as expired, not revoked. Idempotent, so a
    /// runner can call it on every pass.
    pub fn expire_api_keys(
        &mut self,
        now: i64,
        job_retention_secs: i64,
    ) -> Result<u32, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ids = {
            let mut stmt = tx.prepare(
                "SELECT id FROM api_keys WHERE revoked_at IS NULL
                   AND expires_at IS NOT NULL AND expires_at <= ?1
                   AND (EXISTS (SELECT 1 FROM monitors WHERE owner = api_keys.id AND enabled = 1)
                        OR EXISTS (SELECT 1 FROM jobs WHERE owner = api_keys.id
                                   AND status IN ('queued', 'running', 'interrupted')))",
            )?;
            stmt.query_map([now], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        for id in &ids {
            tear_down_work(&tx, id, now, job_retention_secs)?;
        }
        tx.commit()?;
        Ok(u32::try_from(ids.len()).unwrap_or(u32::MAX))
    }
}

/// One key's state in the index a restore replaced (I2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorKey {
    pub id: String,
    pub revoked_at: Option<i64>,
    pub expires_at: Option<i64>,
}

/// What [`Store::carry_key_state`] changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CarriedKeys {
    /// Keys revoked here: revoked in the replaced index, or not in it at all.
    pub revoked: Vec<String>,
    /// Keys whose earlier expiry was taken from the replaced index.
    pub expiry_carried: Vec<String>,
    /// The changes above were committed, but the expiry sweep that follows them failed.
    pub expiry_sweep_failed: Option<String>,
}

/// Whether [`Store::carry_key_state`] would change any of the `restored` key rows: a key
/// revoked in `prior` or absent from it that is not revoked yet, or an earlier expiry in
/// `prior`. Reads nothing, so a restore can leave a backup copy byte-exact when it is `false`.
pub fn carry_needed(prior: &[PriorKey], restored: &[PriorKey]) -> bool {
    restored.iter().any(|key| {
        let before = prior.iter().find(|p| p.id == key.id);
        let revoke = before.is_none_or(|p| p.revoked_at.is_some()) && key.revoked_at.is_none();
        let expiry = before
            .and_then(|p| p.expires_at)
            .is_some_and(|earlier| key.expires_at.is_none_or(|e| earlier < e));
        revoke || expiry
    })
}

impl Store {
    /// After a restore: every key that was revoked in the replaced index (`prior`) is revoked
    /// here too, at its original time, and a key `prior` does not have is revoked now; either
    /// way its work is torn down as a revoke does. An earlier `expires_at` in `prior` replaces
    /// a later or missing one here (the expiry sweep then tears its work down). One
    /// transaction: all of it or nothing; the expiry sweep runs after it commits, and its
    /// failure is reported in [`CarriedKeys::expiry_sweep_failed`], not as an error.
    pub fn carry_key_state(
        &mut self,
        prior: &[PriorKey],
        now: i64,
        job_retention_secs: i64,
    ) -> Result<CarriedKeys, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let restored = {
            let mut stmt = tx.prepare(
                "SELECT id, revoked_at, expires_at FROM api_keys ORDER BY created_at, id",
            )?;
            stmt.query_map([], |row| {
                Ok(PriorKey {
                    id: row.get(0)?,
                    revoked_at: row.get(1)?,
                    expires_at: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        let mut carried = CarriedKeys::default();
        for key in &restored {
            let before = prior.iter().find(|p| p.id == key.id);
            let revoke_at = match before {
                None => Some(now),
                Some(p) => p.revoked_at,
            };
            if let Some(at) = revoke_at
                && key.revoked_at.is_none()
            {
                tx.execute(
                    "UPDATE api_keys SET revoked_at = ?2 WHERE id = ?1",
                    params![key.id, at],
                )?;
                tear_down_work(&tx, &key.id, now, job_retention_secs)?;
                carried.revoked.push(key.id.clone());
            }
            if let Some(earlier) = before.and_then(|p| p.expires_at)
                && key.expires_at.is_none_or(|e| earlier < e)
            {
                tx.execute(
                    "UPDATE api_keys SET expires_at = ?2 WHERE id = ?1",
                    params![key.id, earlier],
                )?;
                carried.expiry_carried.push(key.id.clone());
            }
        }
        tx.commit()?;
        // The revocations stand either way; a failed sweep is reported, not an error.
        carried.expiry_sweep_failed = self
            .expire_api_keys(now, job_retention_secs)
            .err()
            .map(|e| e.to_string());
        Ok(carried)
    }
}

/// SQL for the ids of keys that can no longer act at the time bound to `now_param` (such as
/// `?1`): revoked, or past `expires_at`. The one definition every "never a dead key's work"
/// filter uses, so a runner agrees with the auth gate; `now` is the engine clock's.
pub(crate) fn inactive_key_ids_sql(now_param: &str) -> String {
    format!(
        "SELECT id FROM api_keys WHERE revoked_at IS NOT NULL
         OR (expires_at IS NOT NULL AND expires_at <= {now_param})"
    )
}

/// Disables a key's monitors and cancels its active jobs (pending items skipped, kept for
/// `job_retention_secs`).
fn tear_down_work(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    now: i64,
    job_retention_secs: i64,
) -> Result<(), StoreError> {
    tx.execute("UPDATE monitors SET enabled = 0 WHERE owner = ?1", [id])?;
    tx.execute(
        "UPDATE job_items SET status = 'skipped' WHERE status = 'pending' AND job_id IN
         (SELECT id FROM jobs WHERE owner = ?1 AND status IN ('queued', 'running', 'interrupted'))",
        [id],
    )?;
    tx.execute(
        "UPDATE jobs SET status = 'cancelled', finished_at = ?2, expires_at = ?3,
         updated_at = ?2 WHERE owner = ?1 AND status IN ('queued', 'running', 'interrupted')",
        params![id, now, now.saturating_add(job_retention_secs)],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_is_exact() {
        let key = format!("fwk_abcdefg2_{}", "A".repeat(SECRET_LEN));
        assert_eq!(parse(&key), Some(("abcdefg2", &key[13..])));
        assert_eq!(parse(&key[1..]), None);
        assert_eq!(parse(&format!("{key}A")), None);
        assert_eq!(parse(&key.replace("abcdefg2", "abcdefg1")), None);
        assert_eq!(parse(&key.replace("abcdefg2_", "abcdefg2.")), None);
    }

    #[test]
    fn ids_use_the_base32_alphabet() {
        let id = new_id().unwrap();
        assert_eq!(id.len(), ID_LEN);
        assert!(id.bytes().all(|c| BASE32.contains(&c)));
    }
}
