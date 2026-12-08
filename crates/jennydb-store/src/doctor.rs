//! `jennydb doctor`: checks the connection and the installation, and says how to fix
//! what it finds (SPEC 8.2, 5.3).

use jennydb_core::compress::load_object;
use jennydb_core::{Commit, Error, ObjectType};

use crate::conn::TlsMode;
use crate::error::{from_pg, not_initialized};
use crate::migrate::{SCHEMA_VERSION_MAX, SCHEMA_VERSION_MIN};
use crate::{Result, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    /// Works, but someone should look at it.
    Warn,
    /// JennyDB cannot be used until this is fixed.
    Fail,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Ok => "ok",
            CheckStatus::Warn => "warn",
            CheckStatus::Fail => "fail",
        }
    }
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// Stable identifier: `postgres_version`, `encryption`, `schema`, `root_commit`,
    /// `main_branch`, `roles`, `row_level_security`, `audit_log`, `privileges`.
    pub name: &'static str,
    pub status: CheckStatus,
    pub message: String,
    /// What to do about it. Empty when the status is ok.
    pub fix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub checks: Vec<Check>,
    /// The error to report when a check failed (it decides the exit code).
    pub error: Option<Error>,
}

impl DoctorReport {
    pub fn healthy(&self) -> bool {
        self.error.is_none()
    }

    pub fn warnings(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Warn)
            .count()
    }
}

fn ok(name: &'static str, message: impl Into<String>) -> Check {
    Check {
        name,
        status: CheckStatus::Ok,
        message: message.into(),
        fix: String::new(),
    }
}

fn warn(name: &'static str, message: impl Into<String>, fix: impl Into<String>) -> Check {
    Check {
        name,
        status: CheckStatus::Warn,
        message: message.into(),
        fix: fix.into(),
    }
}

fn fail(name: &'static str, message: impl Into<String>, fix: impl Into<String>) -> Check {
    Check {
        name,
        status: CheckStatus::Fail,
        message: message.into(),
        fix: fix.into(),
    }
}

/// The result of re-computing the audit hash chains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditVerification {
    /// Number of audit entries checked.
    pub entries: i64,
    /// Ids of entries whose hash does not match their content, or whose link to the
    /// previous entry of the same branch is broken. Empty when the log is intact.
    pub broken: Vec<i64>,
}

impl Store {
    /// Re-computes every audit hash (SPEC 5.1: one hash chain per branch) and reports
    /// the entries that do not match. A deleted or edited entry breaks the chain of its
    /// branch from that point on. Deleting the newest entries of a branch is not
    /// detectable from the log alone.
    pub async fn verify_audit_log(&self) -> Result<AuditVerification> {
        let client = self.client().await?;
        let row = client
            .query_one(
                "SELECT count(*), coalesce(array_agg(id ORDER BY id) FILTER (WHERE NOT good), '{}') \
                 FROM (SELECT id, \
                         hash = sha256(coalesce(prev_hash, '\\x'::bytea) || convert_to(concat_ws('|', \
                           ref_name, action, encode(old_commit, 'hex'), encode(new_commit, 'hex'), actor, \
                           (extract(epoch FROM at) * 1000000)::bigint::text), 'UTF8')) \
                         AND prev_hash IS NOT DISTINCT FROM lag(hash) OVER (PARTITION BY ref_name ORDER BY id) \
                         AS good \
                       FROM jennydb.audit_log) checked",
                &[],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        Ok(AuditVerification {
            entries: row.get(0),
            broken: row.get(1),
        })
    }

    /// Runs every check. Only a broken connection is returned as an error; everything
    /// else is reported as a check.
    pub async fn doctor(&self) -> Result<DoctorReport> {
        let client = self.client().await?;
        let pg = |e: tokio_postgres::Error| from_pg(&e);
        let mut checks = Vec::new();
        let mut error: Option<Error> = None;

        // ---- Postgres version -------------------------------------------------------
        let row = client
            .query_one(
                "SELECT current_setting('server_version_num')::int, current_setting('server_version')",
                &[],
            )
            .await
            .map_err(pg)?;
        let (version_num, version): (i32, String) = (row.get(0), row.get(1));
        let major = version_num / 10_000;
        checks.push(match major {
            ..15 => {
                error.get_or_insert(crate::error::connection_failed(format_args!(
                    "Postgres {version} is not supported"
                )));
                fail(
                    "postgres_version",
                    format!("Postgres {version} is too old."),
                    "JennyDB needs Postgres 15 or newer. Upgrade the server.",
                )
            }
            15..=18 => ok("postgres_version", format!("Postgres {version}.")),
            _ => warn(
                "postgres_version",
                format!(
                    "Postgres {version} is newer than the versions JennyDB is tested with (15-18)."
                ),
                "It will probably work. Check for a newer JennyDB release.",
            ),
        });

        // ---- Encryption -----------------------------------------------------------
        let encrypted: bool = client
            .query_opt(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .map_err(pg)?
            .is_some_and(|row| row.get(0));
        checks.push(match (encrypted, self.tls, self.local) {
            (true, TlsMode::VerifyFull, _) => {
                ok("encryption", "Encrypted, and the server certificate and host name are verified.")
            }
            (true, mode, _) => warn(
                "encryption",
                format!("Encrypted, but the server is not fully verified (sslmode={}).", mode.as_str()),
                "Add sslmode=verify-full to the connection string, with sslrootcert=<CA bundle> if the \
                 server uses a private CA (for Amazon RDS, the RDS certificate bundle).",
            ),
            (false, _, true) => ok("encryption", "Not encrypted; the server is on this machine."),
            (false, _, false) => warn(
                "encryption",
                "The connection is not encrypted.",
                "Add sslmode=verify-full to the connection string, and enable SSL on the server.",
            ),
        });

        // ---- Schema ---------------------------------------------------------------
        let status = self.schema_status().await?;
        if !status.initialized() {
            checks.push(fail(
                "schema",
                "This database has no jennydb schema.",
                "Run `jennydb init`.",
            ));
            return Ok(DoctorReport {
                checks,
                error: error.or(Some(not_initialized())),
            });
        }
        match status.check() {
            Ok(()) => checks.push(ok(
                "schema",
                format!("Schema migrations {:?} are applied.", status.applied),
            )),
            Err(e) => {
                checks.push(fail(
                    "schema",
                    format!(
                        "Schema migrations {:?} are applied; this client supports {SCHEMA_VERSION_MIN}-{SCHEMA_VERSION_MAX}.",
                        status.applied
                    ),
                    "Upgrade the jennydb client, or run `jennydb init` to apply missing migrations.",
                ));
                return Ok(DoctorReport {
                    checks,
                    error: error.or(Some(e)),
                });
            }
        }

        // ---- Root commit and main ---------------------------------------------------
        let root = Commit::root();
        let root_id = root.id()?;
        let stored = client
            .query_opt(
                "SELECT kind, codec, raw_size, data FROM jennydb.objects WHERE id = $1::bytea",
                &[&root_id.as_bytes().as_slice()],
            )
            .await
            .map_err(pg)?;
        let root_ok = match stored {
            None => Err("The root commit is missing.".to_owned()),
            Some(row) => {
                let (kind, codec, raw_size, data): (i16, i16, i32, Vec<u8>) =
                    (row.get(0), row.get(1), row.get(2), row.get(3));
                if kind != ObjectType::Commit.tag() as i16 {
                    Err("The root commit is stored with the wrong object kind.".to_owned())
                } else {
                    load_object(
                        &root_id,
                        ObjectType::Commit,
                        codec,
                        raw_size.max(0) as usize,
                        &data,
                    )
                    .map(|_| ())
                    .map_err(|e| e.message)
                }
            }
        };
        checks.push(match root_ok {
            Ok(()) => ok(
                "root_commit",
                format!("Root commit {} is present and intact.", root_id.short()),
            ),
            Err(message) => {
                error.get_or_insert(Error::corrupt(&root_id, &message));
                fail(
                    "root_commit",
                    message,
                    "Run `jennydb init` to restore it; if that fails, restore from backup.",
                )
            }
        });

        let main = client
            .query_opt(
                "SELECT protected, kind FROM jennydb.refs WHERE name = 'main'",
                &[],
            )
            .await
            .map_err(pg)?;
        checks.push(match main {
            None => warn(
                "main_branch",
                "The branch 'main' does not exist.",
                "Run `jennydb init` to create it.",
            ),
            Some(row) if !row.get::<_, bool>(0) => warn(
                "main_branch",
                "The branch 'main' is not protected: agents can write to it directly.",
                "Run `jennydb branch protect main`.",
            ),
            Some(_) => ok("main_branch", "The branch 'main' exists and is protected."),
        });

        // ---- Roles and row-level security -------------------------------------------
        let role_count: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_roles WHERE rolname IN \
                 ('jennydb_reader', 'jennydb_agent', 'jennydb_merger', 'jennydb_admin')",
                &[],
            )
            .await
            .map_err(pg)?
            .get(0);
        let rls: bool = client
            .query_one(
                "SELECT relrowsecurity FROM pg_class WHERE oid = 'jennydb.refs'::regclass",
                &[],
            )
            .await
            .map_err(pg)?
            .get(0);
        if !status.has_roles() {
            checks.push(warn(
                "roles",
                "Roles are not installed (init --no-roles): every connection has the installer's rights \
                 and row-level security is off, so any agent can change any branch, including main.",
                "Run `jennydb init` as a user with CREATEROLE, then give each agent its own login role \
                 that is a member of jennydb_agent.",
            ));
        } else {
            checks.push(if role_count == 4 {
                ok("roles", "The roles jennydb_reader, jennydb_agent, jennydb_merger and jennydb_admin exist.")
            } else {
                warn(
                    "roles",
                    format!("Only {role_count} of the 4 jennydb roles exist on this server."),
                    "Re-create the missing roles (see migrations/0002_roles.sql).",
                )
            });
            checks.push(if rls {
                ok("row_level_security", "Row-level security is enabled on branches.")
            } else {
                warn(
                    "row_level_security",
                    "Row-level security is disabled on jennydb.refs: agents can change each other's branches.",
                    "Run: ALTER TABLE jennydb.refs ENABLE ROW LEVEL SECURITY;",
                )
            });
        }

        // ---- Audit log ------------------------------------------------------------
        // SPEC-GAP: the whole log is re-hashed on every run; fine until logs get large.
        let audit = self.verify_audit_log().await?;
        checks.push(if audit.broken.is_empty() {
            ok(
                "audit_log",
                format!(
                    "All {} audit entries match their hash chain.",
                    audit.entries
                ),
            )
        } else {
            let first = audit.broken[0];
            error.get_or_insert(crate::error::internal(format_args!(
                "the audit log was modified ({} entries do not match, first id {first})",
                audit.broken.len()
            )));
            fail(
                "audit_log",
                format!(
                    "{} of {} audit entries do not match their hash chain (first id {first}): \
                     the log was edited or entries were removed.",
                    audit.broken.len(),
                    audit.entries
                ),
                "Treat this as a security incident: find out who can write jennydb.audit_log.",
            )
        });

        // ---- What this connection may do --------------------------------------------
        let row = client
            .query_one(
                "SELECT current_user::text, \
                        (SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname = current_user), \
                        pg_has_role((SELECT relowner FROM pg_class WHERE oid = 'jennydb.refs'::regclass), 'USAGE')",
                &[],
            )
            .await
            .map_err(pg)?;
        let (user, bypass, owner): (String, Option<bool>, bool) =
            (row.get(0), row.get(1), row.get(2));
        checks.push(if bypass.unwrap_or(false) || owner {
            warn(
                "privileges",
                format!(
                    "Connected as '{user}', which owns the JennyDB tables or bypasses row-level security: \
                     nothing stops this connection from changing any branch."
                ),
                "Fine for administration. Agents should connect with their own login role that is a \
                 member of jennydb_agent.",
            )
        } else {
            ok("privileges", format!("Connected as '{user}', subject to row-level security."))
        });

        Ok(DoctorReport { checks, error })
    }
}
