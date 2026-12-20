//! Coordination: task leases and a small shared key-value store (SPEC 6.7).
//!
//! A lease is a mutual-exclusion claim with an expiry, so agents do not do the same work
//! twice. The key-value store holds small JSON values with a version number for
//! conditional writes.
//!
//! The holder of a lease and the writer of a value are names the client states. The
//! database additionally stamps the role that wrote each row (`db_user`), and with roles
//! installed a lease can only be extended, taken over or released by the role that holds
//! it (or by anyone once it has expired). The key-value store stays shared: any agent may
//! write any key, with the version check as the only guard.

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
    // Names are shown to other agents (for example in LEASE_HELD), so no control
    // characters: they could carry terminal escapes or fake instructions on a new line.
    if name.chars().any(char::is_control) {
        return Err(Error::invalid_argument(
            field,
            "must not contain control characters",
        ));
    }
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
        let ttl = f64::from(ttl_seconds);
        // Two statements instead of the spec's single INSERT .. ON CONFLICT DO UPDATE:
        // with row-level security on leases, DO UPDATE raises an error for a row the
        // caller may not update, where "held by someone else" is the right answer.
        // Each statement is atomic, and the unique key decides races: of many concurrent
        // claims exactly one gets a row.
        let extend_or_take_over = format!(
            "UPDATE jennydb.leases \
             SET holder = $2, acquired_at = clock_timestamp(), \
                 expires_at = clock_timestamp() + make_interval(secs => $3) \
             WHERE key = $1 AND (expires_at < clock_timestamp() OR holder = $2) \
             RETURNING {LEASE_COLUMNS}"
        );
        let insert = format!(
            "INSERT INTO jennydb.leases (key, holder, expires_at) \
             VALUES ($1, $2, clock_timestamp() + make_interval(secs => $3)) \
             ON CONFLICT (key) DO NOTHING \
             RETURNING {LEASE_COLUMNS}"
        );
        let pg = |e: tokio_postgres::Error| from_pg(&e);
        // update, insert, update: the last one covers a lease that expired in between.
        for sql in [&extend_or_take_over, &insert, &extend_or_take_over] {
            if let Some(row) = client
                .query_opt(sql, &[&key, &holder, &ttl])
                .await
                .map_err(pg)?
            {
                return Ok(Some(lease_from(&row)));
            }
        }
        Ok(None)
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
            "SELECT {LEASE_COLUMNS} FROM jennydb.leases WHERE key = $1 AND expires_at >= clock_timestamp()"
        );
        let row = client
            .query_opt(&sql, &[&key])
            .await
            .map_err(|e| from_pg(&e))?;
        Ok(row.as_ref().map(lease_from))
    }

    /// The claims that have not expired, by key, at most `limit` of them, and how many
    /// there are in all.
    pub async fn leases(&self, limit: usize) -> Result<(Vec<Lease>, u64)> {
        let client = self.client().await?;
        let sql = format!(
            "SELECT {LEASE_COLUMNS} FROM jennydb.leases WHERE expires_at >= clock_timestamp() \
             ORDER BY key LIMIT $1"
        );
        let rows = client
            .query(&sql, &[&(limit as i64)])
            .await
            .map_err(|e| from_pg(&e))?;
        let total: i64 = client
            .query_one(
                "SELECT count(*) FROM jennydb.leases WHERE expires_at >= clock_timestamp()",
                &[],
            )
            .await
            .map_err(|e| from_pg(&e))?
            .get(0);
        Ok((rows.iter().map(lease_from).collect(), total.max(0) as u64))
    }

    /// Releases `key` if `holder` holds it. Returns whether a lease was released;
    /// releasing a lease you do not hold does nothing.
    pub async fn release(&self, key: &str, holder: &str) -> Result<bool> {
        let key = check_key("key", key)?;
        let holder = check_name("holder", holder)?;
        let client = self.client().await?;
        // Through a function, not DELETE: agents have no table-level DELETE (it would
        // also let them lock the table). The function removes the lease only for the
        // database role that holds it, or once it has expired.
        let row = client
            .query_one("SELECT jennydb.release_lease($1, $2)", &[&key, &holder])
            .await
            .map_err(|e| from_pg(&e))?;
        Ok(row.get(0))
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
        match jennydb_core::json::parse(value.as_bytes()) {
            Err(_) => return Err(Error::invalid_argument("value", "must be valid JSON")),
            // Postgres jsonb cannot store U+0000.
            Ok(parsed) if parsed.contains_nul() => {
                return Err(Error::invalid_argument(
                    "value",
                    "must not contain the character U+0000",
                ));
            }
            Ok(_) => {}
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
