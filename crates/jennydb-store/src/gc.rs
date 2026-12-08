//! Garbage collection (SPEC 6.8). Run as `jennydb_admin` or the owner.
//!
//! Everything reachable from a branch, a tag, or a pending merge request is kept, and so
//! is everything younger than the grace period (24 hours unless configured), which
//! protects data that was written but not committed to a branch yet.
//!
//! Two things the spec's outline leaves open, and how they are handled:
//!
//! - **Old garbage that new data points at.** A writer that finds an object already
//!   stored does not write it again. If that object was unreachable and old, and the
//!   new Node that now uses it is not on a branch yet, the outline would delete the
//!   object and keep the Node. So everything younger than the grace period counts as a
//!   root: what it refers to is kept, however old.
//! - **Writers running at the same time.** A writer's transaction that has not
//!   committed is invisible to the collector, and a writer relies on what it found
//!   stored a moment ago. The collector therefore locks the tables it reads against
//!   writes (not against reads) for the duration of its one transaction, and every
//!   writing transaction starts by taking the ordinary write lock on `objects`
//!   ([`WRITER_GUARD`]). So a writer either sees the collector's result, or the
//!   collector waits for it. Agents cannot take the collector's lock themselves; it
//!   needs a table-level right they do not have. A dry run takes no lock.
//!
//! SPEC-GAP: the spec deletes in batches of 10000 rows. Mark and sweep here are one
//! transaction under one lock, so batches would not shorten anything; the deletes are
//! single statements. Run the collector off-peak: writers pause while it runs, and a
//! writer that has waited two minutes fails with an error that says to retry.

use std::time::Duration;

use crate::error::from_pg;
use crate::{Result, Store};

pub const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 3600);

/// The first statement of every transaction that writes objects, commits or merges.
///
/// A writer first looks at what is already stored and then relies on it (it does not
/// store an object again; it commits Nodes it found to exist). The collector must not
/// delete anything in between. An INSERT, even one that inserts no row, takes the
/// ordinary write lock on `objects`, which the collector's lock excludes: from here on
/// either the collector has finished, or it waits for this transaction.
///
/// (Agents cannot use `LOCK TABLE`: that needs a table-level right they deliberately do
/// not have.)
#[doc(hidden)]
///
/// It also bounds how long this transaction waits for any lock (the session default
/// set when a connection is made does not survive every connection pooler): a writer
/// that meets a long collection, or a row someone else keeps locked, fails with an
/// error that says to retry instead of waiting without end.
pub const WRITER_GUARD: &str = "SET LOCAL lock_timeout = '120s'; \
     INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) \
     SELECT NULL::bytea, 1::smallint, 0::smallint, 0, ''::bytea WHERE false";

/// What a collection removed, or for a dry run would remove.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GcReport {
    pub dry_run: bool,
    /// Branches past their expiry (never protected or held ones).
    pub expired_branches: u64,
    pub commits: u64,
    pub nodes: u64,
    /// All objects removed, including those of the commits and nodes above.
    pub objects: u64,
    /// Bytes the removed objects occupied.
    pub bytes: u64,
}

// The tables whose rows decide what is live, `objects` first: writers also take their
// first write lock on `objects`, so the two cannot wait for each other in a cycle.
const LOCK: &str = "LOCK TABLE jennydb.objects, jennydb.object_refs, jennydb.nodes, jennydb.node_parents, \
     jennydb.commits, jennydb.commit_parents, jennydb.commit_adds, jennydb.commit_retracts, \
     jennydb.commit_paths, jennydb.attestations, jennydb.refs, jennydb.merge_queue \
     IN SHARE ROW EXCLUSIVE MODE";

// Marks what is live into temporary tables, given the cutoff time ($1).
const MARK: &str = "
CREATE TEMP TABLE jennydb_gc_commits ON COMMIT DROP AS
  WITH RECURSIVE live(id) AS (
    SELECT commit_id::bytea FROM jennydb.refs
    UNION SELECT source_commit::bytea FROM jennydb.merge_queue WHERE status IN ('queued', 'running')
    UNION SELECT id::bytea FROM jennydb.commits WHERE inserted_at >= $1
    UNION SELECT p.parent_id::bytea FROM jennydb.commit_parents p JOIN live ON p.commit_id = live.id
  ) SELECT id FROM live;
CREATE UNIQUE INDEX ON jennydb_gc_commits (id);

CREATE TEMP TABLE jennydb_gc_nodes ON COMMIT DROP AS
  WITH RECURSIVE live(id) AS (
    SELECT a.node_id::bytea FROM jennydb.commit_adds a JOIN jennydb_gc_commits c ON c.id = a.commit_id
    UNION SELECT r.node_id::bytea FROM jennydb.commit_retracts r JOIN jennydb_gc_commits c ON c.id = r.commit_id
    UNION SELECT p.node_id::bytea FROM jennydb.commit_paths p JOIN jennydb_gc_commits c ON c.id = p.commit_id
          WHERE p.node_id IS NOT NULL
    UNION SELECT id::bytea FROM jennydb.nodes WHERE created_at >= $1
    UNION SELECT np.parent::bytea FROM jennydb.node_parents np JOIN live ON np.child = live.id
  ) SELECT id FROM live;
CREATE UNIQUE INDEX ON jennydb_gc_nodes (id);

CREATE TEMP TABLE jennydb_gc_objects ON COMMIT DROP AS
  WITH RECURSIVE live(id) AS (
    SELECT id FROM jennydb_gc_commits
    UNION SELECT id FROM jennydb_gc_nodes
    UNION SELECT id::bytea FROM jennydb.objects WHERE created_at >= $1
    UNION SELECT r.dst::bytea FROM jennydb.object_refs r JOIN live ON r.src = live.id
  ) SELECT id FROM live;
CREATE UNIQUE INDEX ON jennydb_gc_objects (id);
";

// What would go: rows that are not live. (Everything younger than the cutoff is live.)
const COUNT: &str = "
SELECT (SELECT count(*) FROM jennydb.commits c WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_commits l WHERE l.id = c.id)),
       (SELECT count(*) FROM jennydb.nodes n WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_nodes l WHERE l.id = n.id)),
       count(*), coalesce(sum(octet_length(o.data)), 0)::bigint
FROM jennydb.objects o WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_objects l WHERE l.id = o.id)";

// Removes them, rows that point at a row before the row itself.
const SWEEP: &str = "
DELETE FROM jennydb.commit_parents x WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_commits l WHERE l.id = x.commit_id);
DELETE FROM jennydb.commit_adds x     WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_commits l WHERE l.id = x.commit_id);
DELETE FROM jennydb.commit_retracts x WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_commits l WHERE l.id = x.commit_id);
DELETE FROM jennydb.commit_paths x    WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_commits l WHERE l.id = x.commit_id);
DELETE FROM jennydb.attestations x    WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_commits l WHERE l.id = x.commit_id);
DELETE FROM jennydb.commits x         WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_commits l WHERE l.id = x.id);
DELETE FROM jennydb.node_parents x    WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_nodes l WHERE l.id = x.child);
DELETE FROM jennydb.nodes x           WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_nodes l WHERE l.id = x.id);
DELETE FROM jennydb.object_refs x     WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_objects l WHERE l.id = x.src);
DELETE FROM jennydb.objects x         WHERE NOT EXISTS (SELECT 1 FROM jennydb_gc_objects l WHERE l.id = x.id);
";

impl Store {
    /// Collects garbage. With `dry_run`, only reports what would be removed. `grace` is
    /// how long unreferenced data is kept after it was written (`None`: 24 hours).
    pub async fn gc(&self, dry_run: bool, grace: Option<Duration>) -> Result<GcReport> {
        let pg = |e: tokio_postgres::Error| from_pg(&e);
        let grace = grace.unwrap_or(DEFAULT_GRACE);
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(pg)?;
        tx.batch_execute("SET LOCAL search_path = pg_catalog, pg_temp")
            .await
            .map_err(pg)?;
        if !dry_run {
            tx.batch_execute(LOCK).await.map_err(pg)?;
        }
        let mut report = GcReport {
            dry_run,
            ..GcReport::default()
        };

        // 1. Expired branches. Protected and held ones are never touched.
        const EXPIRED: &str =
            "expires_at < now() AND NOT protected AND NOT legal_hold AND kind = 'branch'";
        report.expired_branches = if dry_run {
            let n: i64 = tx
                .query_one(
                    &format!("SELECT count(*) FROM jennydb.refs WHERE {EXPIRED}"),
                    &[],
                )
                .await
                .map_err(pg)?
                .get(0);
            n as u64
        } else {
            tx.execute(&format!("DELETE FROM jennydb.refs WHERE {EXPIRED}"), &[])
                .await
                .map_err(pg)?
        };

        // 2-5. Mark. The cutoff is one fixed instant for the whole run.
        // (A dry run still counts expired branches as roots: it deleted nothing.)
        let cutoff: std::time::SystemTime = tx
            .query_one(
                "SELECT now() - make_interval(secs => $1)",
                &[&grace.as_secs_f64()],
            )
            .await
            .map_err(pg)?
            .get(0);
        for statement in MARK.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if statement.contains("$1") {
                // CREATE TABLE AS cannot take parameters; the cutoff goes in as a literal
                // produced by the server itself from a timestamp value.
                let literal: String = tx
                    .query_one(
                        "SELECT quote_literal($1::timestamptz::text) || '::timestamptz'",
                        &[&cutoff],
                    )
                    .await
                    .map_err(pg)?
                    .get(0);
                tx.batch_execute(&statement.replace("$1", &literal))
                    .await
                    .map_err(pg)?;
            } else {
                tx.batch_execute(statement).await.map_err(pg)?;
            }
        }

        // 6-7. Count, then sweep.
        let row = tx.query_one(COUNT, &[]).await.map_err(pg)?;
        report.commits = row.get::<_, i64>(0) as u64;
        report.nodes = row.get::<_, i64>(1) as u64;
        report.objects = row.get::<_, i64>(2) as u64;
        report.bytes = row.get::<_, i64>(3) as u64;
        if dry_run {
            // Nothing was changed; the temporary tables go away with the transaction.
            tx.rollback().await.map_err(pg)?;
        } else {
            tx.batch_execute(SWEEP).await.map_err(pg)?;
            tx.commit().await.map_err(pg)?;
        }
        Ok(report)
    }
}
