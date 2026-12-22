//! Schema migrations and `jennydb init` (SPEC 5.3).
//!
//! The migration files live in `migrations/` and are compiled into the binary. A
//! released file is never edited; changes are new numbered files.

use jennydb_core::compress::compress;
use jennydb_core::{Commit, Error, ErrorCode, ObjectType};

use crate::error::{from_pg, not_initialized, schema_mismatch};
use crate::{Result, Store};

/// One migration file.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Every migration this build knows, in order.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../../migrations/0001_init.sql"),
    },
    Migration {
        version: 2,
        name: "roles",
        sql: include_str!("../../../migrations/0002_roles.sql"),
    },
    Migration {
        version: 3,
        name: "functions",
        sql: include_str!("../../../migrations/0003_functions.sql"),
    },
    Migration {
        version: 4,
        name: "impact",
        sql: include_str!("../../../migrations/0004_impact.sql"),
    },
    Migration {
        version: 5,
        name: "access",
        sql: include_str!("../../../migrations/0005_access.sql"),
    },
    Migration {
        version: 6,
        name: "ancestors_plan",
        sql: include_str!("../../../migrations/0006_ancestors_plan.sql"),
    },
];

/// The roles migration. It needs CREATEROLE, so `init --no-roles` leaves it out and a
/// database without it is still usable (without row-level security).
pub const ROLES_MIGRATION: i32 = 2;
/// The oldest and newest schema versions this build can work with.
pub const SCHEMA_VERSION_MIN: i32 = 1;
pub const SCHEMA_VERSION_MAX: i32 = 6;
/// Migrations after this one only add functions that new features use. A database
/// without them still works for everything else, so upgrading the client does not stop
/// agents before an admin has run `jennydb init`; the new features say what is missing.
pub const REQUIRED_VERSION_MAX: i32 = 3;

const MAIN: &str = "main";

#[derive(Debug, Clone, Copy, Default)]
pub struct InitOptions {
    /// Skip the roles migration (`jennydb init --no-roles`).
    pub no_roles: bool,
}

/// What `init` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitReport {
    /// Migrations applied by this run. Empty when the database was up to date.
    pub applied: Vec<i32>,
    /// Every migration applied to the database after this run.
    pub schema_versions: Vec<i32>,
    /// Hex id of the root commit: the same in every JennyDB instance.
    pub root_commit: String,
    /// Whether roles and row-level security are installed.
    pub roles: bool,
}

/// Which migrations a database has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaStatus {
    /// Applied versions, ascending. Empty when the schema does not exist.
    pub applied: Vec<i32>,
}

impl SchemaStatus {
    pub fn initialized(&self) -> bool {
        !self.applied.is_empty()
    }

    /// Migrations this build has that the database does not, the roles one aside.
    pub fn pending(&self) -> Vec<i32> {
        MIGRATIONS
            .iter()
            .map(|m| m.version)
            .filter(|v| *v != ROLES_MIGRATION && !self.applied.contains(v))
            .collect()
    }

    pub fn has_roles(&self) -> bool {
        self.applied.contains(&ROLES_MIGRATION)
    }

    /// Checks that this build can work with the database.
    pub fn check(&self) -> Result<()> {
        let Some(&newest) = self.applied.last() else {
            return Err(not_initialized());
        };
        if newest > SCHEMA_VERSION_MAX {
            return Err(schema_mismatch(
                newest,
                SCHEMA_VERSION_MIN,
                SCHEMA_VERSION_MAX,
            ));
        }
        // Every required migration except the optional roles one must be present.
        let missing = MIGRATIONS.iter().any(|m| {
            m.version != ROLES_MIGRATION
                && m.version <= REQUIRED_VERSION_MAX
                && !self.applied.contains(&m.version)
        });
        if missing {
            return Err(schema_mismatch(
                newest,
                SCHEMA_VERSION_MIN,
                SCHEMA_VERSION_MAX,
            ));
        }
        Ok(())
    }
}

fn foreign_schema(owner: &str) -> Error {
    Error::new(
        ErrorCode::PermissionDenied,
        format!(
            "A schema named jennydb already exists and belongs to '{owner}', not to the current user."
        ),
        "Run `jennydb init` as that owner, or have an admin drop the schema first.",
    )
}

pub(crate) async fn applied_versions(
    client: &impl deadpool_postgres::GenericClient,
) -> Result<Vec<i32>> {
    let exists: bool = client
        .query_one(
            "SELECT to_regclass('jennydb.schema_migrations') IS NOT NULL",
            &[],
        )
        .await
        .map_err(|e| from_pg(&e))?
        .get(0);
    if !exists {
        return Ok(Vec::new());
    }
    let rows = client
        .query(
            "SELECT version FROM jennydb.schema_migrations ORDER BY version",
            &[],
        )
        .await
        .map_err(|e| from_pg(&e))?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

impl Store {
    /// Reads which migrations the database has.
    pub async fn schema_status(&self) -> Result<SchemaStatus> {
        let client = self.client().await?;
        Ok(SchemaStatus {
            applied: applied_versions(&client).await?,
        })
    }

    /// Fails with `NOT_INITIALIZED` or `SCHEMA_MISMATCH` unless the database is usable
    /// by this build.
    pub async fn ensure_ready(&self) -> Result<()> {
        self.schema_status().await?.check()
    }

    /// `jennydb init`: applies every missing migration, then makes sure the root commit
    /// and the protected branch `main` exist. All in one transaction, so a failed run
    /// leaves nothing behind. Safe to run again, and safe to run concurrently.
    pub async fn init(&self, options: InitOptions) -> Result<InitReport> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(|e| from_pg(&e))?;
        let pg = |e: tokio_postgres::Error| from_pg(&e);

        // Resolve every unqualified name in pg_catalog only, for the whole transaction:
        // init runs with the installer's rights, and a function planted in a schema on
        // the search path (for example public.to_timestamp(integer)) would otherwise be
        // called in its place. Any database user can hold the advisory lock below, so
        // waiting for it is bounded.
        tx.batch_execute("SET LOCAL search_path = pg_catalog; SET LOCAL lock_timeout = '30s'")
            .await
            .map_err(pg)?;
        // One init at a time per database.
        tx.execute(
            "SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtext('jennydb:init'::text)::bigint)",
            &[],
        )
        .await
        .map_err(|e| {
            if e.code().is_some_and(|c| c.code() == "55P03") {
                return Error::new(
                    ErrorCode::ConnectionFailed,
                    "Another session holds the lock that serializes `jennydb init`.",
                    "Check JENNYDB_URL and that the database is reachable. Another init may be running, \
                     or a session is holding the advisory lock 'jennydb:init'; retry when it is gone.",
                );
            }
            from_pg(&e)
        })?;

        // Only the owner of the schema installs or upgrades it, and the comparison is
        // exact: a superuser passes every membership test, so "is a member of the owner"
        // would let a superuser install into, or "upgrade", a schema that someone else
        // prepared. (An admin who is not the owner uses SET ROLE to become it.)
        // Everything inside the schema must belong to that same owner too.
        let foreign: Option<String> = tx
            .query_opt(
                "SELECT pg_get_userbyid(n.nspowner)::text FROM pg_namespace n \
                 WHERE n.nspname = 'jennydb' AND ( \
                      n.nspowner <> current_user::regrole \
                   OR EXISTS (SELECT 1 FROM pg_class c WHERE c.relnamespace = n.oid AND c.relowner <> n.nspowner) \
                   OR EXISTS (SELECT 1 FROM pg_proc p WHERE p.pronamespace = n.oid AND p.proowner <> n.nspowner) \
                   OR EXISTS (SELECT 1 FROM pg_type t WHERE t.typnamespace = n.oid AND t.typowner <> n.nspowner))",
                &[],
            )
            .await
            .map_err(pg)?
            .map(|row| row.get(0));
        if let Some(owner) = foreign {
            return Err(foreign_schema(&owner));
        }

        let before = applied_versions(&tx).await?;
        if let Some(&newest) = before.last()
            && newest > SCHEMA_VERSION_MAX
        {
            return Err(schema_mismatch(
                newest,
                SCHEMA_VERSION_MIN,
                SCHEMA_VERSION_MAX,
            ));
        }

        if before.is_empty() {
            // A first install. A superuser passes the membership test above for any
            // owner, so here the schema must either not exist, or be an empty schema
            // owned by exactly this user. Anything else was prepared by someone else.
            let existing = tx
                .query_opt(
                    "SELECT pg_get_userbyid(n.nspowner)::text, n.nspowner = current_user::regrole, \
                            EXISTS (SELECT 1 FROM pg_class c WHERE c.relnamespace = n.oid) \
                         OR EXISTS (SELECT 1 FROM pg_proc p WHERE p.pronamespace = n.oid) \
                         OR EXISTS (SELECT 1 FROM pg_type t WHERE t.typnamespace = n.oid) \
                     FROM pg_namespace n WHERE n.nspname = 'jennydb'",
                    &[],
                )
                .await
                .map_err(pg)?;
            if let Some(row) = existing {
                let (owner, mine, occupied): (String, bool, bool) =
                    (row.get(0), row.get(1), row.get(2));
                if !mine || occupied {
                    return Err(foreign_schema(&owner));
                }
            }
        }

        let mut applied = Vec::new();
        for migration in MIGRATIONS {
            let skip = before.contains(&migration.version)
                || (options.no_roles && migration.version == ROLES_MIGRATION);
            if skip {
                continue;
            }
            tx.batch_execute(migration.sql).await.map_err(|e| {
                let mapped = from_pg(&e);
                if migration.version == ROLES_MIGRATION && mapped.code == ErrorCode::PermissionDenied {
                    return Error::new(
                        ErrorCode::PermissionDenied,
                        format!("Cannot create the jennydb roles: {}", mapped.message),
                        "Run `jennydb init` as a user with CREATEROLE, or use `jennydb init --no-roles`.",
                    );
                }
                mapped
            })?;
            applied.push(migration.version);
        }

        if before.is_empty() {
            // The schema must now be ours. If another session created it between the
            // check and the migration, everything above went into their schema: undo.
            let ours: bool = tx
                .query_one(
                    "SELECT nspowner = current_user::regrole FROM pg_namespace WHERE nspname = 'jennydb'",
                    &[],
                )
                .await
                .map_err(pg)?
                .get(0);
            if !ours {
                return Err(foreign_schema("another role"));
            }
        }

        // The root commit has fixed content, so its id is the same everywhere.
        let root = Commit::root();
        let body = root.encode()?;
        let id = root.id()?;
        let (codec, data) = compress(&body);
        tx.execute(
            "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) \
             VALUES ($1::bytea, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING",
            &[
                &id.as_bytes().as_slice(),
                &(ObjectType::Commit.tag() as i16),
                &codec.number(),
                &(body.len() as i32),
                &&*data,
            ],
        )
        .await
        .map_err(pg)?;
        tx.execute(
            "INSERT INTO jennydb.commits (id, author, generation, created_at) \
             VALUES ($1::bytea, $2, 0, 'epoch'::timestamptz) ON CONFLICT (id) DO NOTHING",
            &[&id.as_bytes().as_slice(), &root.author],
        )
        .await
        .map_err(pg)?;
        tx.execute(
            "INSERT INTO jennydb.refs (name, commit_id, protected) VALUES ($1, $2::bytea, true) \
             ON CONFLICT (name) DO NOTHING",
            &[&MAIN, &id.as_bytes().as_slice()],
        )
        .await
        .map_err(pg)?;

        let schema_versions = applied_versions(&tx).await?;
        tx.commit().await.map_err(pg)?;
        Ok(InitReport {
            applied,
            roles: schema_versions.contains(&ROLES_MIGRATION),
            schema_versions,
            root_commit: id.to_hex(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_numbered_in_order_and_record_themselves() {
        for (i, m) in MIGRATIONS.iter().enumerate() {
            assert_eq!(m.version, i as i32 + 1);
            let marker = format!(
                "INSERT INTO jennydb.schema_migrations (version) VALUES ({});",
                m.version
            );
            assert!(
                m.sql.contains(&marker),
                "migration {} must record itself",
                m.version
            );
        }
        assert_eq!(MIGRATIONS.last().unwrap().version, SCHEMA_VERSION_MAX);
    }

    #[test]
    fn migrations_use_no_extensions() {
        for m in MIGRATIONS {
            let lower = m.sql.to_lowercase();
            assert!(
                !lower.contains("create extension"),
                "migration {} uses an extension",
                m.version
            );
        }
    }

    #[test]
    fn schema_status_checks() {
        let status = |applied: &[i32]| SchemaStatus {
            applied: applied.to_vec(),
        };
        assert_eq!(
            status(&[]).check().unwrap_err().code,
            ErrorCode::NotInitialized
        );
        assert!(status(&[1, 3]).check().is_ok(), "roles are optional");
        assert!(status(&[1, 2, 3]).check().is_ok());
        assert!(!status(&[1, 3]).has_roles());
        assert!(status(&[1, 2, 3]).has_roles());
        // Migration 4 only adds functions: without it the database still works.
        assert!(status(&[1, 2, 3]).check().is_ok());
        assert_eq!(status(&[1, 2, 3]).pending(), vec![4, 5, 6]);
        assert!(status(&[1, 2, 3, 4, 5, 6]).pending().is_empty());
        assert!(status(&[1, 2, 3, 4]).check().is_ok());
        let e = status(&[1, 2, 3, 4, 5, 6, 7]).check().unwrap_err();
        assert_eq!(e.code, ErrorCode::SchemaMismatch);
        assert!(
            e.hint
                .starts_with("Database is at version 7, this client supports 1")
        );
        // A required migration is missing: an older installation, upgraded by `init`.
        for older in [&[1][..], &[1, 2], &[2]] {
            assert_eq!(
                status(older).check().unwrap_err().code,
                ErrorCode::SchemaMismatch
            );
        }
    }
}
