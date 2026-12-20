//! The merge queue and its worker (SPEC 6.6).
//!
//! Agents enqueue a request; a worker that holds the merger role takes requests in
//! order and merges them, one transaction per request, so that a failing request never
//! affects the others.
//!
//! What the worker decides, not the requester (SPEC appendix A.2):
//! - for a protected target, the merge policy is the worker's configured policy; the
//!   policy sent with the request is ignored;
//! - for an unprotected target, the worker merges only when the database role that
//!   enqueued the request owns that branch. Without this, anyone could have the worker
//!   write into someone else's branch.
//!
//! SPEC-GAP: the spec takes the request and merges inside one transaction. Here the
//! worker first marks the request `running` (a short transaction), then merges, then
//! records the outcome. A request left `running` by a worker that died is put back in
//! the queue after `stale_after`; merging twice is harmless, because a merge of
//! something already merged does nothing.

use std::time::Duration;

use jennydb_core::{Error, ErrorCode, ObjectId};
use jennydb_store::Store;
use jennydb_store::error::from_pg;

use crate::{CommandGate, Gate, Outcome, Policy, Result, merge};

/// A request in the merge queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRequest {
    pub id: i64,
    pub source: String,
    pub target: String,
    /// `queued`, `running`, `done` or `failed`.
    pub status: String,
    pub result_commit: Option<ObjectId>,
    pub error_code: Option<String>,
    pub error_detail: Option<String>,
}

const REQUEST_COLUMNS: &str =
    "id, source, target, status, result_commit::bytea, error_code, error_detail";

fn request_from(row: &tokio_postgres::Row) -> MergeRequest {
    MergeRequest {
        id: row.get(0),
        source: row.get(1),
        target: row.get(2),
        status: row.get(3),
        result_commit: row
            .get::<_, Option<&[u8]>>(4)
            .and_then(ObjectId::from_slice),
        error_code: row.get(5),
        error_detail: row.get(6),
    }
}

/// Asks for `source` to be merged into `target`. The source is fixed at its current
/// head: commits made to it afterwards are not part of this request.
pub async fn enqueue(
    store: &Store,
    source: &str,
    target: &str,
    policy: Option<&Policy>,
    requester: &str,
) -> Result<MergeRequest> {
    let source_commit = store.resolve_commit(source).await?;
    store.get_ref(target).await?;
    let requester = jennydb_core::text::canonical_text("agent", requester, 1, 128)?;
    let policy = policy.map_or("{}".to_owned(), policy_json);
    let client = store.connection().await?;
    let row = client
        .query_one(
            &format!(
                "INSERT INTO jennydb.merge_queue (source, source_commit, target, policy, enqueued_by) \
                 VALUES ($1, $2::bytea, $3, $4::text::jsonb, $5) RETURNING {REQUEST_COLUMNS}"
            ),
            &[&source, &source_commit.as_bytes().as_slice(), &target, &policy, &requester],
        )
        .await
        .map_err(|e| from_pg(&e))?;
    Ok(request_from(&row))
}

/// A request with what it did, or where it stands: what an agent that submitted it
/// needs in order to know whether its work is in the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestReport {
    pub request: MergeRequest,
    /// For a request that is `done`: `fast_forward`, `merged`, or `already_merged`
    /// (nothing on the source was new to the target).
    pub outcome: Option<&'static str>,
    /// For a request that is `done`: the paths this merge recorded as conflicts. The
    /// target kept its own value for each; the source's value did not get in.
    pub conflicts: Vec<String>,
    /// For a request that is `queued` or `running`: how many requests go before it.
    pub ahead: Option<i64>,
    /// Seconds since the request was queued.
    pub waited_seconds: i64,
}

/// Looks up a request and works out what it did. Nothing is stored for this beyond the
/// request itself: the merge commit a worker makes for a request has the request's
/// source commit as its second parent, and the conflicts it records name that commit.
pub async fn request_report(store: &Store, id: i64) -> Result<RequestReport> {
    let client = store.connection().await?;
    let pg = |e: tokio_postgres::Error| from_pg(&e);
    let row = client
        .query_opt(
            &format!(
                "SELECT {REQUEST_COLUMNS}, source_commit::bytea, \
                 floor(extract(epoch FROM now() - enqueued_at))::bigint \
                 FROM jennydb.merge_queue WHERE id = $1"
            ),
            &[&id],
        )
        .await
        .map_err(pg)?
        .ok_or_else(|| {
            Error::invalid_argument("request_id", "there is no merge request with this id")
        })?;
    let request = request_from(&row);
    let source_commit = ObjectId::from_slice(row.get::<_, &[u8]>(7));
    let waited_seconds: i64 = row.get(8);
    let mut report = RequestReport {
        request,
        outcome: None,
        conflicts: Vec::new(),
        ahead: None,
        waited_seconds,
    };
    match report.request.status.as_str() {
        "queued" | "running" => {
            let ahead: i64 = client
                .query_one(
                    "SELECT count(*) FROM jennydb.merge_queue \
                     WHERE status IN ('queued', 'running') AND id < $1",
                    &[&id],
                )
                .await
                .map_err(pg)?
                .get(0);
            report.ahead = Some(ahead);
        }
        "done" => {
            let (Some(result), Some(source)) = (report.request.result_commit, source_commit) else {
                return Ok(report);
            };
            // A request that found its source already merged reports the target's head,
            // which an earlier request made. That commit, and its conflicts, belong to
            // the earliest request that reports it.
            let first: Option<i64> = client
                .query_one(
                    "SELECT min(id) FROM jennydb.merge_queue \
                     WHERE status = 'done' AND target = $1 AND result_commit = $2::bytea",
                    &[&report.request.target, &result.as_bytes().as_slice()],
                )
                .await
                .map_err(pg)?
                .get(0);
            if first.is_some_and(|first| first != id) {
                report.outcome = Some("already_merged");
                return Ok(report);
            }
            if result == source {
                report.outcome = Some("fast_forward");
                return Ok(report);
            }
            let made_here = client
                .query_opt(
                    "SELECT 1 FROM jennydb.commit_parents \
                     WHERE commit_id = $1::bytea AND ord = 1 AND parent_id = $2::bytea",
                    &[&result.as_bytes().as_slice(), &source.as_bytes().as_slice()],
                )
                .await
                .map_err(pg)?
                .is_some();
            if !made_here {
                report.outcome = Some("already_merged");
                return Ok(report);
            }
            report.outcome = Some("merged");
            report.conflicts = client
                .query(
                    "SELECT path FROM jennydb.conflicts \
                     WHERE merge_commit = $1::bytea AND target = $2 ORDER BY id",
                    &[&result.as_bytes().as_slice(), &report.request.target],
                )
                .await
                .map_err(pg)?
                .iter()
                .map(|r| r.get(0))
                .collect();
        }
        _ => {}
    }
    Ok(report)
}

/// Looks up a request.
pub async fn request_status(store: &Store, id: i64) -> Result<MergeRequest> {
    let client = store.connection().await?;
    let row = client
        .query_opt(
            &format!("SELECT {REQUEST_COLUMNS} FROM jennydb.merge_queue WHERE id = $1"),
            &[&id],
        )
        .await
        .map_err(|e| from_pg(&e))?;
    row.as_ref().map(request_from).ok_or_else(|| {
        Error::invalid_argument("request_id", "there is no merge request with this id")
    })
}

fn policy_json(policy: &Policy) -> String {
    let rule = |r: crate::Rule| match r {
        crate::Rule::Ours => "ours",
        crate::Rule::Theirs => "theirs",
        crate::Rule::Lww => "lww",
        crate::Rule::Fail => "fail",
    };
    use jennydb_core::json::Json;
    let paths: Vec<(String, Json)> = policy
        .paths
        .iter()
        .map(|(p, r)| (p.clone(), Json::String(rule(*r).to_owned())))
        .collect();
    let object = Json::object(vec![
        (
            "default".to_owned(),
            Json::String(rule(policy.default).to_owned()),
        ),
        ("no_ff".to_owned(), Json::Bool(policy.no_ff)),
        (
            "paths".to_owned(),
            Json::object(paths).unwrap_or(Json::Null),
        ),
    ])
    .unwrap_or(Json::Null);
    String::from_utf8(object.to_jcs()).unwrap_or_else(|_| "{}".to_owned())
}

/// A gate for merges into one target, as configured in `jennydb.toml`.
#[derive(Debug, Clone)]
pub struct GateConfig {
    /// The target branch the gate applies to; `None` applies it to every target.
    pub target: Option<String>,
    pub gate: CommandGate,
}

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Recorded as the author of merge commits.
    pub author: String,
    /// The policy for protected targets.
    pub policy: Policy,
    pub gates: Vec<GateConfig>,
    /// How long to wait when the queue is empty.
    pub idle: Duration,
    /// A request `running` for longer than this is assumed abandoned and queued again.
    pub stale_after: Duration,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        WorkerConfig {
            author: "merge-worker".to_owned(),
            policy: Policy::default(),
            gates: Vec::new(),
            idle: Duration::from_millis(500),
            stale_after: Duration::from_secs(600),
        }
    }
}

/// Processes the merge queue.
pub struct Worker {
    store: Store,
    config: WorkerConfig,
}

/// A request the worker has taken.
struct Job {
    id: i64,
    source: String,
    source_commit: ObjectId,
    target: String,
    policy: String,
    requester_role: String,
}

impl Worker {
    pub fn new(store: Store, config: WorkerConfig) -> Worker {
        Worker { store, config }
    }

    /// Takes the oldest queued request, if any, and marks it `running`. Several workers
    /// can do this at once: each request is taken by one of them.
    async fn take(&self) -> Result<Option<Job>> {
        let client = self.store.connection().await?;
        // Requests abandoned by a worker that died go back in the queue first.
        client
            .execute(
                "UPDATE jennydb.merge_queue SET status = 'queued' \
                 WHERE status = 'running' AND started_at < now() - make_interval(secs => $1)",
                &[&self.config.stale_after.as_secs_f64()],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        let row = client
            .query_opt(
                "UPDATE jennydb.merge_queue SET status = 'running', started_at = now(), attempts = attempts + 1 \
                 WHERE id = (SELECT id FROM jennydb.merge_queue WHERE status = 'queued' \
                             ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1) \
                 RETURNING id, source, source_commit::bytea, target, policy::text, db_user",
                &[],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        let Some(row) = row else { return Ok(None) };
        let source_commit = ObjectId::from_slice(row.get(2))
            .ok_or_else(|| Error::invalid_argument("source_commit", "is not a commit id"))?;
        Ok(Some(Job {
            id: row.get(0),
            source: row.get(1),
            source_commit,
            target: row.get(3),
            policy: row.get(4),
            requester_role: row.get(5),
        }))
    }

    async fn process(&self, job: &Job) -> Result<ObjectId> {
        let target = self.store.get_ref(&job.target).await?;
        let policy = if target.protected {
            self.config.policy.clone()
        } else {
            if target.owner != job.requester_role {
                return Err(Error::new(
                    ErrorCode::PermissionDenied,
                    format!(
                        "Branch '{}' belongs to '{}', and the merge was requested by '{}'.",
                        job.target, target.owner, job.requester_role
                    ),
                    "You can only write branches you own. Use jennydb_branch to get yours.",
                ));
            }
            Policy::from_json(&job.policy)?
        };
        let gates: Vec<&dyn Gate> = self
            .config
            .gates
            .iter()
            .filter(|g| g.target.as_deref().is_none_or(|t| t == job.target))
            .map(|g| &g.gate as &dyn Gate)
            .collect();
        let result = merge(
            &self.store,
            &job.source_commit,
            &job.source,
            &job.target,
            &policy,
            &gates,
            &self.config.author,
        )
        .await?;
        debug_assert!(matches!(
            result.outcome,
            Outcome::AlreadyMerged | Outcome::FastForward | Outcome::Merged
        ));
        Ok(result.head)
    }

    /// Processes one request. Returns its id, or `None` when the queue was empty. An
    /// error is returned only when the queue itself cannot be read or written; a merge
    /// that fails is recorded on its request and is not an error here.
    pub async fn run_once(&self) -> Result<Option<i64>> {
        let Some(job) = self.take().await? else {
            return Ok(None);
        };
        let outcome = self.process(&job).await;
        let client = self.store.connection().await?;
        match outcome {
            Ok(head) => client
                .execute(
                    "UPDATE jennydb.merge_queue SET status = 'done', result_commit = $2::bytea, \
                            error_code = NULL, error_detail = NULL, finished_at = now() WHERE id = $1",
                    &[&job.id, &head.as_bytes().as_slice()],
                )
                .await,
            Err(e) => client
                .execute(
                    "UPDATE jennydb.merge_queue SET status = 'failed', error_code = $2, error_detail = $3, \
                            finished_at = now() WHERE id = $1",
                    &[&job.id, &e.code.as_str(), &e.hint],
                )
                .await,
        }
        .map_err(|e| from_pg(&e))?;
        Ok(Some(job.id))
    }

    /// Processes requests until `stop` resolves. Waits `idle` when the queue is empty,
    /// and keeps going after an error (for example a database restart).
    pub async fn run(&self, stop: impl Future<Output = ()>) {
        let mut stop = std::pin::pin!(stop);
        loop {
            let pause = match self.run_once().await {
                Ok(Some(_)) => continue,
                Ok(None) => self.config.idle,
                Err(_) => self.config.idle.max(Duration::from_secs(1)),
            };
            tokio::select! {
                _ = &mut stop => return,
                _ = tokio::time::sleep(pause) => {}
            }
        }
    }
}
