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
];

/// The roles migration. It needs CREATEROLE, so `init --no-roles` leaves it out and a
/// database without it is still usable (without row-level security).
pub const ROLES_MIGRATION: i32 = 2;
/// The oldest and newest schema versions this build can work with.
pub const SCHEMA_VERSION_MIN: i32 = 1;
pub const SCHEMA_VERSION_MAX: i32 = 2;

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
        // Every migration except the optional roles one must be present.
        let missing = MIGRATIONS
            .iter()
            .any(|m| m.version != ROLES_MIGRATION && !self.applied.contains(&m.version));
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

async fn applied_versions(client: &impl deadpool_postgres::GenericClient) -> Result<Vec<i32>> {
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

        // One init at a time per database.
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext('jennydb:init'))",
            &[],
        )
        .await
        .map_err(pg)?;

        // Only the owner of the schema installs or upgrades it. This also refuses a
        // schema that someone else created first: it could carry objects we would
        // then trust.
        let foreign_owner: Option<String> = tx
            .query_opt(
                "SELECT pg_get_userbyid(nspowner)::text FROM pg_namespace \
                 WHERE nspname = 'jennydb' AND NOT pg_has_role(nspowner, 'USAGE')",
                &[],
            )
            .await
            .map_err(pg)?
            .map(|row| row.get(0));
        if let Some(owner) = foreign_owner {
            return Err(Error::new(
                ErrorCode::PermissionDenied,
                format!("The schema jennydb is owned by '{owner}', not by the current user."),
                "Run `jennydb init` as that owner, or have an admin drop the schema first.",
            ));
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
             VALUES ($1::bytea, $2, 0, to_timestamp(0)) ON CONFLICT (id) DO NOTHING",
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
        assert!(status(&[1]).check().is_ok(), "roles are optional");
        assert!(status(&[1, 2]).check().is_ok());
        assert!(!status(&[1]).has_roles());
        assert!(status(&[1, 2]).has_roles());
        let e = status(&[1, 2, 3]).check().unwrap_err();
        assert_eq!(e.code, ErrorCode::SchemaMismatch);
        assert!(
            e.hint
                .starts_with("Database is at version 3, this client supports 1")
        );
        assert_eq!(
            status(&[2]).check().unwrap_err().code,
            ErrorCode::SchemaMismatch
        );
    }
}
