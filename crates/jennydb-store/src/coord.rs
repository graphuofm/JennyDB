//! Coordination: task leases and a small shared key-value store (SPEC 6.7).
//!
//! A lease is a mutual-exclusion claim with an expiry, so agents do not do the same work
//! twice. The key-value store holds small JSON values with a version number for
//! conditional writes.
//!
//! Both are cooperative: the holder of a lease and the writer of a value are names the
//! client states, as in the spec. They coordinate honest agents; they are not an access
//! control mechanism.

use jennydb_core::text::nfc;
use jennydb_core::{Error, ErrorCode};

use crate::error::from_pg;
use crate::{Result, Store};

/// SPEC-GAP: limits the spec does not give. Keys are short identifiers; the key-value
/// store is "small" (SPEC 1.2), so values are capped at 64 KiB of JSON text.
pub const MAX_KEY_BYTES: usize = 512;
pub const MAX_HOLDER_CHARS: usize = 128;
pub const MAX_TTL_SECONDS: u32 = 30 * 24 * 3600;
pub const MAX_KV_VALUE_BYTES: usize = 65536;

/// A lease that is currently held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub key: String,
    pub holder: String,
    /// Expiry as Unix milliseconds.
    pub expires_at_ms: i64,
    /// Expiry as an RFC 3339 UTC timestamp, e.g. `2026-12-08T09:30:00Z`.
    pub expires_at: String,
}

fn check_key(field: &str, key: &str) -> Result<String> {
    let key = nfc(key);
    if key.is_empty() || key.len() > MAX_KEY_BYTES || key.chars().any(char::is_control) {
        return Err(Error::invalid_argument(
            field,
            format_args!("must be 1-{MAX_KEY_BYTES} bytes without control characters"),
        ));
    }
    Ok(key.into_owned())
}

fn check_name(field: &str, name: &str) -> Result<String> {
    jennydb_core::text::canonical_text(field, name, 1, MAX_HOLDER_CHARS)
}

fn lease_held(lease: &Lease) -> Error {
    Error::new(
        ErrorCode::LeaseHeld,
        format!("The lease '{}' is held by '{}'.", lease.key, lease.holder),
        format!(
            "Held by {} until {}. Pick another task, or check back later.",
            lease.holder, lease.expires_at
        ),
    )
}

fn version_mismatch(key: &str, current: i64) -> Error {
    Error::new(
        ErrorCode::VersionMismatch,
        format!("The value of '{key}' is at version {current}, not the expected version."),
        format!("Current version is {current}. Read the value again, then retry."),
    )
}

const LEASE_COLUMNS: &str = "key, holder, (extract(epoch FROM expires_at) * 1000)::bigint, \
     to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";

fn lease_from(row: &tokio_postgres::Row) -> Lease {
    Lease {
        key: row.get(0),
        holder: row.get(1),
        expires_at_ms: row.get(2),
        expires_at: row.get(3),
    }
}

impl Store {
    /// Claims `key` for `holder` for `ttl_seconds`. Returns the lease, or `None` when
    /// someone else holds it. Claiming a lease you already hold extends it.
    pub async fn claim(&self, key: &str, holder: &str, ttl_seconds: u32) -> Result<Option<Lease>> {
        let key = check_key("key", key)?;
        let holder = check_name("holder", holder)?;
        if ttl_seconds == 0 || ttl_seconds > MAX_TTL_SECONDS {
            return Err(Error::invalid_argument(
                "ttl_seconds",
                format_args!("must be between 1 and {MAX_TTL_SECONDS}"),
            ));
        }
        let client = self.client().await?;
        // One statement: atomic, so of many concurrent claims exactly one gets a row.
        let sql = format!(
            "INSERT INTO jennydb.leases (key, holder, expires_at) \
             VALUES ($1, $2, now() + make_interval(secs => $3)) \
             ON CONFLICT (key) DO UPDATE \
               SET holder = EXCLUDED.holder, acquired_at = now(), expires_at = EXCLUDED.expires_at \
               WHERE jennydb.leases.expires_at < now() OR jennydb.leases.holder = EXCLUDED.holder \
             RETURNING {LEASE_COLUMNS}"
        );
        let row = client
            .query_opt(&sql, &[&key, &holder, &f64::from(ttl_seconds)])
            .await
            .map_err(|e| from_pg(&e))?;
        Ok(row.as_ref().map(lease_from))
    }

    /// Like [`Store::claim`], but being held by someone else is the error `LEASE_HELD`,
    /// which names the holder and the expiry.
    pub async fn claim_or_fail(&self, key: &str, holder: &str, ttl_seconds: u32) -> Result<Lease> {
        // The lease can expire or be released between the failed claim and the lookup;
        // in that case simply try again.
        for _ in 0..3 {
            if let Some(lease) = self.claim(key, holder, ttl_seconds).await? {
                return Ok(lease);
            }
            if let Some(current) = self.lease(key).await? {
                return Err(lease_held(&current));
            }
        }
        Err(crate::error::internal(
            "the lease kept changing hands while it was being claimed",
        ))
    }

    /// The current holder of `key`, if it is held and not expired.
    pub async fn lease(&self, key: &str) -> Result<Option<Lease>> {
        let key = check_key("key", key)?;
        let client = self.client().await?;
        let sql = format!(
            "SELECT {LEASE_COLUMNS} FROM jennydb.leases WHERE key = $1 AND expires_at >= now()"
        );
        let row = client
            .query_opt(&sql, &[&key])
            .await
            .map_err(|e| from_pg(&e))?;
        Ok(row.as_ref().map(lease_from))
    }

    /// Releases `key` if `holder` holds it. Returns whether a lease was released;
    /// releasing a lease you do not hold does nothing.
    pub async fn release(&self, key: &str, holder: &str) -> Result<bool> {
        let key = check_key("key", key)?;
        let holder = check_name("holder", holder)?;
        let client = self.client().await?;
        let n = client
            .execute(
                "DELETE FROM jennydb.leases WHERE key = $1 AND holder = $2",
                &[&key, &holder],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        Ok(n == 1)
    }

    /// Reads a value: `(JSON text, version)`, or `None` when the key does not exist.
    pub async fn kv_get(&self, key: &str) -> Result<Option<(String, i64)>> {
        let key = check_key("key", key)?;
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT value::text, version FROM jennydb.kv WHERE key = $1",
                &[&key],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        Ok(row.map(|r| (r.get(0), r.get(1))))
    }

    /// Conditional write. `value` is JSON text. `expected_version` is the version the
    /// caller last read; 0 means "the key must not exist yet". Returns the new version.
    /// If the stored version differs, fails with `VERSION_MISMATCH`, whose hint carries
    /// the current version.
    pub async fn kv_set(
        &self,
        key: &str,
        value: &str,
        expected_version: i64,
        updated_by: &str,
    ) -> Result<i64> {
        let key = check_key("key", key)?;
        let updated_by = check_name("updated_by", updated_by)?;
        if expected_version < 0 {
            return Err(Error::invalid_argument(
                "expected_version",
                "must be 0 or greater",
            ));
        }
        if value.len() > MAX_KV_VALUE_BYTES {
            return Err(Error::invalid_argument(
                "value",
                format_args!("must be at most {MAX_KV_VALUE_BYTES} bytes of JSON"),
            ));
        }
        // Checked here so that malformed JSON is the caller's error, not a database one.
        if jennydb_core::json::parse(value.as_bytes()).is_err() {
            return Err(Error::invalid_argument("value", "must be valid JSON"));
        }
        let client = self.client().await?;
        let written = if expected_version == 0 {
            client
                .query_opt(
                    "INSERT INTO jennydb.kv (key, value, updated_by) VALUES ($1, $2::text::jsonb, $3) \
                     ON CONFLICT (key) DO NOTHING RETURNING version",
                    &[&key, &value, &updated_by],
                )
                .await
        } else {
            client
                .query_opt(
                    "UPDATE jennydb.kv SET value = $2::text::jsonb, version = version + 1, \
                            updated_by = $4, updated_at = now() \
                     WHERE key = $1 AND version = $3 RETURNING version",
                    &[&key, &value, &expected_version, &updated_by],
                )
                .await
        }
        .map_err(|e| from_pg(&e))?;
        if let Some(row) = written {
            return Ok(row.get(0));
        }
        let current: i64 = client
            .query_opt("SELECT version FROM jennydb.kv WHERE key = $1", &[&key])
            .await
            .map_err(|e| from_pg(&e))?
            .map_or(0, |r| r.get(0));
        Err(version_mismatch(&key, current))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_follow_the_spec_templates() {
        let lease = Lease {
            key: "subgoal/lemma-42".into(),
            holder: "a17".into(),
            expires_at_ms: 0,
            expires_at: "2026-12-08T09:30:00Z".into(),
        };
        let e = lease_held(&lease);
        assert_eq!(e.code, ErrorCode::LeaseHeld);
        assert_eq!(
            e.hint,
            "Held by a17 until 2026-12-08T09:30:00Z. Pick another task, or check back later."
        );
        let e = version_mismatch("k", 7);
        assert_eq!(e.code, ErrorCode::VersionMismatch);
        assert_eq!(
            e.hint,
            "Current version is 7. Read the value again, then retry."
        );
    }

    #[test]
    fn keys_and_names_are_validated() {
        assert!(check_key("key", "subgoal/lemma-42").is_ok());
        assert!(check_key("key", &"k".repeat(512)).is_ok());
        for bad in ["", "a\nb", &"k".repeat(513)] {
            assert_eq!(
                check_key("key", bad).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
        }
        assert_eq!(
            check_key("key", "cafe\u{301}").unwrap(),
            "caf\u{e9}",
            "keys are NFC-normalized"
        );
        assert!(check_name("holder", "").is_err());
        assert!(check_name("holder", &"h".repeat(129)).is_err());
    }
}
