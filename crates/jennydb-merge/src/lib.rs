//! JennyDB merge (SPEC 6.4 and 6.5): common ancestor, fast-forward, union merge of
//! Nodes, three-way merge of named paths with a policy, conflicts, and gates.
//!
//! A merge is one database transaction. The set of visible Nodes after a merge is the
//! union of both sides, so Nodes never conflict; only named paths can, and the policy
//! says who wins.
//!
//! Protected branches are merged through a queue: agents [`enqueue`] a request and a
//! [`Worker`] with the merger role processes it, running the configured gates
//! (in-process ones or external commands, see [`CommandGate`]).
//!
//! Before anything is merged, every commit and Node that the target does not have yet
//! is checked against its object: the bytes must hash to the id, and the query rows the
//! database serves must say exactly what the object says. Postgres cannot check this
//! itself, and anyone who can write may have stored a lying row under a new id. This
//! check is what keeps such rows out of a protected branch (SPEC appendix A.2).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use jennydb_core::compress::{compress, load_object};
use jennydb_core::json::{self, Json};
use jennydb_core::node::DEFAULT_CONTENT_TYPE;
use jennydb_core::{Commit, Error, ErrorCode, Node, ObjectId, ObjectType};
use jennydb_store::error::from_pg;
use jennydb_store::{CommitInfo, NodeInfo, Store};

mod command_gate;
mod queue;

pub use command_gate::CommandGate;
pub use queue::{
    GateConfig, MergeRequest, RequestReport, Worker, WorkerConfig, enqueue, request_report,
    request_status,
};

pub type Result<T> = std::result::Result<T, Error>;

const BATCH: usize = 1000;

/// How to settle a named path that both sides changed to different values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Keep the target's value.
    Ours,
    /// Take the source's value.
    Theirs,
    /// Whichever side set the path later wins; on a tie, the source.
    Lww,
    /// Keep the target's value and record a conflict for someone to resolve.
    Fail,
}

impl Rule {
    fn parse(s: &str) -> Option<Rule> {
        match s {
            "ours" => Some(Rule::Ours),
            "theirs" => Some(Rule::Theirs),
            "lww" => Some(Rule::Lww),
            "fail" => Some(Rule::Fail),
            _ => None,
        }
    }
}

/// A merge policy (SPEC 7.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// The rule for paths that no prefix matches. `fail` unless set.
    pub default: Rule,
    /// Rules by path prefix; the longest matching prefix wins.
    pub paths: BTreeMap<String, Rule>,
    /// Always create a merge commit, even when the target could simply move forward.
    pub no_ff: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            default: Rule::Fail,
            paths: BTreeMap::new(),
            no_ff: false,
        }
    }
}

impl Policy {
    /// Parses `{"default": "fail", "paths": {"plan/": "lww"}, "no_ff": false}`.
    /// Every key is optional; `{}` is the default policy.
    pub fn from_json(text: &str) -> Result<Policy> {
        let bad = |reason: &str| Error::invalid_argument("policy", reason);
        let Ok(Json::Object(entries)) = json::parse(text.as_bytes()) else {
            return Err(bad("must be a JSON object"));
        };
        let rule = |value: &Json| match value {
            Json::String(s) => {
                Rule::parse(s).ok_or_else(|| bad("a rule must be ours, theirs, lww or fail"))
            }
            _ => Err(bad("a rule must be ours, theirs, lww or fail")),
        };
        let mut policy = Policy::default();
        for (key, value) in &entries {
            match (key.as_str(), value) {
                ("default", v) => policy.default = rule(v)?,
                ("no_ff", Json::Bool(b)) => policy.no_ff = *b,
                ("paths", Json::Object(paths)) => {
                    for (prefix, v) in paths {
                        policy.paths.insert(prefix.clone(), rule(v)?);
                    }
                }
                _ => return Err(bad("has an unknown key or a value of the wrong type")),
            }
        }
        Ok(policy)
    }

    /// The rule for a path: the longest prefix in `paths` that it starts with, else the
    /// default.
    pub fn rule_for(&self, path: &str) -> Rule {
        self.paths
            .iter()
            .filter(|(prefix, _)| path.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map_or(self.default, |(_, rule)| *rule)
    }
}

/// What a gate decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub pass: bool,
    /// Why, in words an agent can act on.
    pub reason: String,
    /// The Node the gate objects to, if it names one.
    pub node: Option<ObjectId>,
}

impl Verdict {
    pub fn pass() -> Verdict {
        Verdict {
            pass: true,
            reason: String::new(),
            node: None,
        }
    }

    pub fn reject(reason: impl Into<String>) -> Verdict {
        Verdict {
            pass: false,
            reason: reason.into(),
            node: None,
        }
    }
}

/// A check that the new Nodes of a merge must pass (SPEC 6.5). Implement it directly, or
/// use an external command through the merge worker.
pub trait Gate: Send + Sync {
    fn name(&self) -> &str;

    /// Looks at the Nodes the merge would make visible on the target.
    fn check<'a>(
        &'a self,
        nodes: &'a [NodeInfo],
    ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'a>>;
}

/// What a merge did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The source was already contained in the target; nothing changed.
    AlreadyMerged,
    /// The target simply moved forward to the source commit.
    FastForward,
    /// A merge commit with two parents was created.
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    pub outcome: Outcome,
    /// The head of the target after the merge.
    pub head: ObjectId,
    /// Paths recorded as conflicts (policy `fail`); the target's value was kept.
    pub conflicts: Vec<String>,
    /// How many Nodes became visible on the target.
    pub new_nodes: usize,
}

/// An unresolved or resolved conflict on a named path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub id: i64,
    pub target: String,
    pub path: String,
    pub base_node: Option<ObjectId>,
    pub ours_node: Option<ObjectId>,
    pub theirs_node: Option<ObjectId>,
    /// `open` or `resolved`.
    pub status: String,
}

fn gate_rejected(gate: &str, verdict: &Verdict) -> Error {
    let node = verdict.node.map_or("the change".to_owned(), |n| n.short());
    Error::new(
        ErrorCode::GateRejected,
        format!(
            "The merge was rejected by gate '{gate}': {}",
            verdict.reason
        ),
        format!(
            "Gate '{gate}' rejected {node}: {}. Fix it on your branch and submit again.",
            verdict.reason
        ),
    )
}

fn ref_error(code: ErrorCode, name: &str) -> Error {
    match code {
        ErrorCode::RefProtected => Error::new(
            ErrorCode::RefProtected,
            format!("Branch '{name}' is protected."),
            "Write to your own branch (jennydb_branch), then submit it with jennydb_merge.",
        ),
        ErrorCode::RefNotFound => Error::new(
            ErrorCode::RefNotFound,
            format!("There is no branch or tag '{name}'."),
            "Create it with jennydb_branch, or list branches with jennydb_status.",
        ),
        _ => Error::new(
            ErrorCode::PermissionDenied,
            format!("Permission denied: branch '{name}' is not yours to merge into."),
            "You can only write branches you own. Use jennydb_branch to get yours.",
        ),
    }
}

fn id_of(bytes: &[u8]) -> Result<ObjectId> {
    ObjectId::from_slice(bytes).ok_or_else(|| {
        Error::new(
            ErrorCode::Internal,
            "An id in the database is not 32 bytes.",
            "Unexpected error (ref merge-id). Report it; retrying may not help.",
        )
    })
}

fn opt_id(bytes: Option<&[u8]>) -> Result<Option<ObjectId>> {
    bytes.map(id_of).transpose()
}

fn keys(ids: &[ObjectId]) -> Vec<&[u8]> {
    ids.iter().map(|id| id.as_bytes().as_slice()).collect()
}

type Tx<'a> = deadpool_postgres::Transaction<'a>;
/// A path both sides changed differently: `(path, base, ours, theirs)`.
type PathConflict = (String, Option<ObjectId>, Option<ObjectId>, Option<ObjectId>);

/// Checks that the query rows of `commits` say what the commit objects say.
async fn verify_commits(tx: &Tx<'_>, commits: &[ObjectId]) -> Result<()> {
    for batch in commits.chunks(BATCH) {
        let rows = tx
            .query(
                "SELECT c.id::bytea, c.author, c.message, c.generation, c.idempotency_key, \
                        (extract(epoch FROM c.created_at) * 1000)::bigint, \
                        o.kind, o.codec, o.raw_size, o.data, \
                        ARRAY(SELECT p.parent_id::bytea FROM jennydb.commit_parents p WHERE p.commit_id = c.id ORDER BY p.ord), \
                        ARRAY(SELECT a.node_id::bytea FROM jennydb.commit_adds a WHERE a.commit_id = c.id ORDER BY a.node_id), \
                        ARRAY(SELECT r.node_id::bytea FROM jennydb.commit_retracts r WHERE r.commit_id = c.id ORDER BY r.node_id), \
                        ARRAY(SELECT cp.path FROM jennydb.commit_paths cp WHERE cp.commit_id = c.id ORDER BY cp.path COLLATE \"C\"), \
                        ARRAY(SELECT cp.node_id::bytea FROM jennydb.commit_paths cp WHERE cp.commit_id = c.id ORDER BY cp.path COLLATE \"C\"), \
                        coalesce((SELECT max(pc.generation) FROM jennydb.commit_parents p \
                                  JOIN jennydb.commits pc ON pc.id = p.parent_id WHERE p.commit_id = c.id), -1), \
                        c.db_user \
                 FROM jennydb.commits c JOIN jennydb.objects o ON o.id = c.id \
                 WHERE c.id = ANY($1::bytea[])",
                &[&keys(batch)],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        if rows.len() != batch.len() {
            let found: Vec<ObjectId> = rows
                .iter()
                .filter_map(|r| ObjectId::from_slice(r.get(0)))
                .collect();
            let missing = batch
                .iter()
                .find(|id| !found.contains(id))
                .unwrap_or(&batch[0]);
            return Err(Error::corrupt(
                missing,
                "the commit has no object or no query row",
            ));
        }
        for row in rows {
            let id = id_of(row.get(0))?;
            let who: String = row.get(16);
            let lying = |what: &str| {
                Error::corrupt(
                    &id,
                    format_args!(
                        "its {what} in the query tables does not match the commit object (written by database role '{who}')"
                    ),
                )
            };
            if row.get::<_, i16>(6) != ObjectType::Commit.tag() as i16 {
                return Err(lying("kind"));
            }
            let body = load_object(
                &id,
                ObjectType::Commit,
                row.get(7),
                row.get::<_, i32>(8).max(0) as usize,
                row.get(9),
            )?;
            let commit = Commit::decode(&body)?;
            let ids = |i: usize| -> Result<Vec<ObjectId>> {
                row.get::<_, Vec<Vec<u8>>>(i)
                    .iter()
                    .map(|b| id_of(b))
                    .collect()
            };
            let path_names: Vec<String> = row.get(13);
            let path_targets: Vec<Option<Vec<u8>>> = row.get(14);
            let paths: Vec<(String, Option<ObjectId>)> = path_names
                .into_iter()
                .zip(path_targets)
                .map(|(p, t)| Ok((p, opt_id(t.as_deref())?)))
                .collect::<Result<_>>()?;
            let checks = [
                ("author", commit.author == row.get::<_, String>(1)),
                ("message", commit.message == row.get::<_, Option<String>>(2)),
                (
                    "generation",
                    commit.generation as i64 == row.get::<_, i64>(3),
                ),
                (
                    "idempotency key",
                    commit.idempotency_key == row.get::<_, Option<String>>(4),
                ),
                (
                    "timestamp",
                    commit.created_at as i64 == row.get::<_, i64>(5),
                ),
                ("parents", commit.parents == ids(10)?),
                ("adds", commit.adds == ids(11)?),
                ("retracts", commit.retracts == ids(12)?),
                ("paths", commit.paths == paths),
                // The generation must follow from the parents (SPEC 4.6); a forged one
                // would decide which side wins a path.
                (
                    "generation order",
                    commit.generation as i64 == row.get::<_, i64>(15) + 1,
                ),
            ];
            if let Some((what, _)) = checks.iter().find(|(_, ok)| !ok) {
                return Err(lying(what));
            }
        }
    }
    Ok(())
}

/// Checks that the query rows of `nodes` say what the Node objects say.
async fn verify_nodes(tx: &Tx<'_>, nodes: &[ObjectId]) -> Result<()> {
    for batch in nodes.chunks(BATCH) {
        let rows = tx
            .query(
                "SELECT n.id::bytea, n.kind, n.content_type, n.payload_tag, n.payload_id::bytea, n.attrs::text, \
                        n.canonical_key::bytea, o.kind, o.codec, o.raw_size, o.data, \
                        ARRAY(SELECT p.parent::bytea FROM jennydb.node_parents p WHERE p.child = n.id ORDER BY p.ord), \
                        (SELECT po.kind FROM jennydb.objects po WHERE po.id = n.payload_id), n.db_user \
                 FROM jennydb.nodes n JOIN jennydb.objects o ON o.id = n.id \
                 WHERE n.id = ANY($1::bytea[])",
                &[&keys(batch)],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        if rows.len() != batch.len() {
            let found: Vec<ObjectId> = rows
                .iter()
                .filter_map(|r| ObjectId::from_slice(r.get(0)))
                .collect();
            let missing = batch
                .iter()
                .find(|id| !found.contains(id))
                .unwrap_or(&batch[0]);
            return Err(Error::corrupt(
                missing,
                "the node has no object or no query row",
            ));
        }
        for row in rows {
            let id = id_of(row.get(0))?;
            let who: String = row.get(13);
            let lying = |what: &str| {
                Error::corrupt(
                    &id,
                    format_args!(
                        "its {what} in the query tables does not match the node object (written by database role '{who}')"
                    ),
                )
            };
            if row.get::<_, i16>(7) != ObjectType::Node.tag() as i16 {
                return Err(lying("kind"));
            }
            let body = load_object(
                &id,
                ObjectType::Node,
                row.get(8),
                row.get::<_, i32>(9).max(0) as usize,
                row.get(10),
            )?;
            let node = Node::decode(&body)?;
            let payload = node.payload.as_ref();
            // attrs: the database returns jsonb text with its own spacing and key order,
            // so the two are compared as JSON values.
            let stored_attrs = json::parse(row.get::<_, &str>(5).as_bytes()).ok();
            let object_attrs = json::parse(node.attrs.as_deref().unwrap_or("{}").as_bytes()).ok();
            let parents: Vec<ObjectId> = row
                .get::<_, Vec<Vec<u8>>>(11)
                .iter()
                .map(|b| id_of(b))
                .collect::<Result<_>>()?;
            let checks = [
                ("kind", node.kind == row.get::<_, String>(1)),
                (
                    "content type",
                    payload.map_or(DEFAULT_CONTENT_TYPE, |p| p.content_type())
                        == row.get::<_, &str>(2),
                ),
                (
                    "payload",
                    payload.map(|p| p.content.tag as i16) == row.get::<_, Option<i16>>(3),
                ),
                (
                    "payload",
                    payload.map(|p| p.content.id) == opt_id(row.get(4))?,
                ),
                (
                    "attrs",
                    stored_attrs.is_some() && stored_attrs == object_attrs,
                ),
                ("canonical key", node.canonical_key == opt_id(row.get(6))?),
                ("derivation", node.derived_from == parents),
                // The content it points at must be stored, as the right kind of object.
                (
                    "payload object",
                    payload.map(|p| p.content.tag as i16) == row.get::<_, Option<i16>>(12),
                ),
            ];
            if let Some((what, _)) = checks.iter().find(|(_, ok)| !ok) {
                return Err(lying(what));
            }
        }
    }
    Ok(())
}

async fn ids_of(
    tx: &Tx<'_>,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<Vec<ObjectId>> {
    let rows = tx.query(sql, params).await.map_err(|e| from_pg(&e))?;
    rows.iter().map(|r| id_of(r.get(0))).collect()
}

/// The common ancestor used as the merge base (SPEC 6.4): the one with the highest
/// generation; among equals, the smallest id.
pub async fn merge_base(store: &Store, x: &ObjectId, y: &ObjectId) -> Result<Option<ObjectId>> {
    let client = store.connection().await?;
    let row = client
        .query_opt(
            "SELECT a.id FROM jennydb.ancestors($1::bytea) a JOIN jennydb.ancestors($2::bytea) b ON a.id = b.id \
             ORDER BY a.generation DESC, a.id ASC LIMIT 1",
            &[&x.as_bytes().as_slice(), &y.as_bytes().as_slice()],
        )
        .await
        .map_err(|e| from_pg(&e))?;
    row.map(|r| id_of(r.get(0))).transpose()
}

/// Merges `source_commit` into the branch `target` (SPEC 6.5).
///
/// `source_name` is only used in the commit message. `author` is recorded as the author
/// of the merge commit. The merge is one transaction that holds a lock on the target,
/// so merges into one target run one at a time.
pub async fn merge(
    store: &Store,
    source_commit: &ObjectId,
    source_name: &str,
    target: &str,
    policy: &Policy,
    gates: &[&dyn Gate],
    author: &str,
) -> Result<MergeResult> {
    // SPEC-GAP: the spec runs the gates inside the merge transaction. A gate can be an
    // external command that takes a minute, and holding the lock on the target and a
    // database connection for that long would stall every other writer. So the gates
    // run first, against the target head as it is now; the transaction then checks that
    // the head is still the same, and if it moved the whole thing is done again.
    for _ in 0..5 {
        let seen_head = if gates.is_empty() {
            None
        } else {
            Some(run_gates(store, source_commit, target, gates).await?)
        };
        if let Some(result) = merge_once(
            store,
            source_commit,
            source_name,
            target,
            policy,
            author,
            seen_head,
        )
        .await?
        {
            return Ok(result);
        }
    }
    Err(Error::new(
        ErrorCode::MergeFailed,
        format!("Branch '{target}' kept changing while the merge was being checked."),
        format!(
            "Branch '{target}' kept changing while the merge was being checked. \
             Retry with jennydb_merge; if it fails again, report the request id."
        ),
    ))
}

/// Runs the gates on the Nodes the merge would make visible, and returns the target
/// head they were computed against. No transaction is open while a gate runs.
async fn run_gates(
    store: &Store,
    source_commit: &ObjectId,
    target: &str,
    gates: &[&dyn Gate],
) -> Result<ObjectId> {
    let head = store.get_ref(target).await?.commit_id;
    let new_nodes: Vec<ObjectId> = {
        let client = store.connection().await?;
        let rows = client
            .query(
                "SELECT n.id::bytea FROM jennydb.nodes_at($1) n \
                 WHERE NOT EXISTS (SELECT 1 FROM jennydb.nodes_at($2) m WHERE m.id = n.id)",
                &[&source_commit.to_hex(), &head.to_hex()],
            )
            .await
            .map_err(|e| from_pg(&e))?;
        rows.iter()
            .map(|r| id_of(r.get(0)))
            .collect::<Result<_>>()?
    };
    let infos = store.node_infos(&new_nodes).await?;
    for gate in gates {
        let verdict = gate.check(&infos).await;
        if !verdict.pass {
            return Err(gate_rejected(gate.name(), &verdict));
        }
    }
    Ok(head)
}

/// One attempt at the merge transaction. `Ok(None)` means the target moved away from
/// `seen_head` (the head the gates looked at) and the caller should start over.
async fn merge_once(
    store: &Store,
    source_commit: &ObjectId,
    source_name: &str,
    target: &str,
    policy: &Policy,
    author: &str,
    seen_head: Option<ObjectId>,
) -> Result<Option<MergeResult>> {
    let pg = |e: tokio_postgres::Error| from_pg(&e);
    let mut client = store.connection().await?;
    let tx = client.transaction().await.map_err(pg)?;
    let source = source_commit.as_bytes().as_slice();
    tx.batch_execute("SET LOCAL search_path = pg_catalog")
        .await
        .map_err(pg)?;
    // Keep the garbage collector out while this transaction relies on what it reads.
    tx.batch_execute(jennydb_store::WRITER_GUARD)
        .await
        .map_err(pg)?;
    // Merges into one target run one at a time because each locks the target's row
    // below. Not an advisory lock: any database user can take one of those and keep
    // it, and with it every merge into the branch. A row of `refs` can only be locked
    // by a role that may move the branch.

    // The target, locked. Row-level security hides rows the caller may not move.
    let locked = tx
        .query_opt(
            "SELECT commit_id::bytea, kind FROM jennydb.refs WHERE name = $1 FOR UPDATE",
            &[&target],
        )
        .await
        .map_err(pg)?;
    let Some(row) = locked else {
        let visible = tx
            .query_opt(
                "SELECT protected FROM jennydb.refs WHERE name = $1",
                &[&target],
            )
            .await
            .map_err(pg)?;
        return Err(match visible {
            None => ref_error(ErrorCode::RefNotFound, target),
            Some(r) if r.get::<_, bool>(0) => ref_error(ErrorCode::RefProtected, target),
            Some(_) => ref_error(ErrorCode::PermissionDenied, target),
        });
    };
    if row.get::<_, &str>(1) != "branch" {
        return Err(Error::invalid_argument(
            "into",
            "is a tag; tags cannot be merged into",
        ));
    }
    let head = id_of(row.get(0))?;
    let head_bytes = head.as_bytes().as_slice();
    if seen_head.is_some_and(|seen| seen != head) {
        return Ok(None);
    }

    let source_exists = tx
        .query_opt(
            "SELECT 1 FROM jennydb.commits WHERE id = $1::bytea",
            &[&source],
        )
        .await
        .map_err(pg)?
        .is_some();
    if !source_exists {
        return Err(Error::new(
            ErrorCode::CommitNotFound,
            format!("There is no commit {source_commit}."),
            "Check the id with jennydb_log.",
        ));
    }

    // Already contained in the target: nothing to do.
    let contained: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM jennydb.ancestors($1::bytea) a WHERE a.id = $2::bytea)",
            &[&head_bytes, &source],
        )
        .await
        .map_err(pg)?
        .get(0);
    if contained {
        return Ok(Some(MergeResult {
            outcome: Outcome::AlreadyMerged,
            head,
            conflicts: Vec::new(),
            new_nodes: 0,
        }));
    }

    // What the target does not have yet, verified against the objects.
    let new_commits = ids_of(
        &tx,
        "SELECT a.id FROM jennydb.ancestors($1::bytea) a \
         WHERE NOT EXISTS (SELECT 1 FROM jennydb.ancestors($2::bytea) b WHERE b.id = a.id)",
        &[&source, &head_bytes],
    )
    .await?;
    verify_commits(&tx, &new_commits).await?;
    let new_nodes = ids_of(
        &tx,
        "SELECT n.id::bytea FROM jennydb.nodes_at($1) n \
         WHERE NOT EXISTS (SELECT 1 FROM jennydb.nodes_at($2) m WHERE m.id = n.id)",
        &[&source_commit.to_hex(), &head.to_hex()],
    )
    .await?;
    // Also Nodes that a new commit names without making them newly visible (retracted
    // again, or only the target of a path): their rows are served to readers as well.
    let mentioned = ids_of(
        &tx,
        "SELECT DISTINCT node FROM ( \
           SELECT node_id::bytea AS node, commit_id FROM jennydb.commit_adds \
           UNION ALL SELECT node_id::bytea, commit_id FROM jennydb.commit_retracts \
           UNION ALL SELECT node_id::bytea, commit_id FROM jennydb.commit_paths WHERE node_id IS NOT NULL) x \
         WHERE x.commit_id = ANY($1::bytea[])",
        &[&keys(&new_commits)],
    )
    .await?;
    let mut to_verify = new_nodes.clone();
    to_verify.extend(mentioned);
    to_verify.sort_unstable();
    to_verify.dedup();
    verify_nodes(&tx, &to_verify).await?;

    // Fast-forward when the target has nothing the source lacks.
    let target_in_source: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM jennydb.ancestors($1::bytea) a WHERE a.id = $2::bytea)",
            &[&source, &head_bytes],
        )
        .await
        .map_err(pg)?
        .get(0);
    if target_in_source && !policy.no_ff {
        tx.execute(
            "UPDATE jennydb.refs SET commit_id = $2::bytea, updated_at = now() WHERE name = $1",
            &[&target, &source],
        )
        .await
        .map_err(pg)?;
        tx.commit().await.map_err(pg)?;
        return Ok(Some(MergeResult {
            outcome: Outcome::FastForward,
            head: *source_commit,
            conflicts: Vec::new(),
            new_nodes: new_nodes.len(),
        }));
    }

    // Three-way merge of the paths that both sides changed since the base.
    let base: Option<Vec<u8>> = tx
        .query_opt(
            "SELECT a.id FROM jennydb.ancestors($1::bytea) a JOIN jennydb.ancestors($2::bytea) b ON a.id = b.id \
             ORDER BY a.generation DESC, a.id ASC LIMIT 1",
            &[&head_bytes, &source],
        )
        .await
        .map_err(pg)?
        .map(|r| r.get(0));
    // For each path changed on both sides: both values, the base value, and when each
    // side last set it (for the lww rule).
    let both = tx
        .query(
            "WITH base AS (SELECT id FROM jennydb.ancestors($3::bytea)), \
                  ours AS (SELECT a.id, a.generation FROM jennydb.ancestors($1::bytea) a \
                           WHERE NOT EXISTS (SELECT 1 FROM base WHERE base.id = a.id)), \
                  theirs AS (SELECT a.id, a.generation FROM jennydb.ancestors($2::bytea) a \
                             WHERE NOT EXISTS (SELECT 1 FROM base WHERE base.id = a.id)), \
                  o AS (SELECT DISTINCT ON (cp.path) cp.path, c.created_at FROM ours x \
                        JOIN jennydb.commit_paths cp ON cp.commit_id = x.id JOIN jennydb.commits c ON c.id = x.id \
                        ORDER BY cp.path, x.generation DESC, x.id DESC), \
                  t AS (SELECT DISTINCT ON (cp.path) cp.path, c.created_at FROM theirs x \
                        JOIN jennydb.commit_paths cp ON cp.commit_id = x.id JOIN jennydb.commits c ON c.id = x.id \
                        ORDER BY cp.path, x.generation DESC, x.id DESC) \
             SELECT o.path, jennydb.path_at($4, o.path), jennydb.path_at($5, o.path), \
                    jennydb.path_at($6, o.path), t.created_at > o.created_at, t.created_at = o.created_at \
             FROM o JOIN t ON t.path = o.path ORDER BY o.path COLLATE \"C\"",
            &[&head_bytes, &source, &base, &head.to_hex(), &source_commit.to_hex(), &base.as_deref().map(jennydb_core::id::to_hex)],
        )
        .await
        .map_err(pg)?;
    let mut resolved: Vec<(String, Option<ObjectId>)> = Vec::new();
    let mut conflicts: Vec<PathConflict> = Vec::new();
    for row in &both {
        let path: String = row.get(0);
        let (ours, theirs, base_node) = (
            opt_id(row.get(1))?,
            opt_id(row.get(2))?,
            opt_id(row.get(3))?,
        );
        let winner = if ours == theirs {
            ours
        } else {
            match policy.rule_for(&path) {
                Rule::Ours => ours,
                Rule::Theirs => theirs,
                Rule::Lww => {
                    let (theirs_later, same_time): (bool, bool) = (row.get(4), row.get(5));
                    if theirs_later || same_time {
                        theirs
                    } else {
                        ours
                    }
                }
                Rule::Fail => {
                    conflicts.push((path.clone(), base_node, ours, theirs));
                    ours
                }
            }
        };
        resolved.push((path, winner));
    }

    let generation: i64 = tx
        .query_one(
            "SELECT max(generation) FROM jennydb.commits WHERE id IN ($1::bytea, $2::bytea)",
            &[&head_bytes, &source],
        )
        .await
        .map_err(pg)?
        .get(0);
    let commit = Commit {
        parents: vec![head, *source_commit],
        adds: Vec::new(),
        retracts: Vec::new(),
        paths: resolved,
        author: author.to_owned(),
        message: Some(format!("merge {source_name} into {target}")),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
        generation: generation as u64 + 1,
        idempotency_key: None,
    }
    .canonical()?;
    let body = commit.encode()?;
    let id = jennydb_core::object_id(ObjectType::Commit, &body);
    let id_bytes = id.as_bytes().as_slice();
    let (codec, data) = compress(&body);
    tx.execute(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ($1::bytea, 4, $2, $3, $4)",
        &[&id_bytes, &codec.number(), &(body.len() as i32), &&*data],
    )
    .await
    .map_err(pg)?;
    tx.execute(
        "INSERT INTO jennydb.commits (id, author, message, generation, created_at) \
         VALUES ($1::bytea, $2, $3, $4, 'epoch'::timestamptz + $5 * interval '1 millisecond')",
        &[
            &id_bytes,
            &commit.author,
            &commit.message,
            &(commit.generation as i64),
            &(commit.created_at as f64),
        ],
    )
    .await
    .map_err(pg)?;
    tx.execute(
        "INSERT INTO jennydb.commit_parents (commit_id, ord, parent_id) \
         VALUES ($1::bytea, 0, $2::bytea), ($1::bytea, 1, $3::bytea)",
        &[&id_bytes, &head_bytes, &source],
    )
    .await
    .map_err(pg)?;
    if !commit.paths.is_empty() {
        let paths: Vec<&str> = commit.paths.iter().map(|p| p.0.as_str()).collect();
        let targets: Vec<Option<&[u8]>> = commit
            .paths
            .iter()
            .map(|p| p.1.as_ref().map(|n| n.as_bytes().as_slice()))
            .collect();
        tx.execute(
            "INSERT INTO jennydb.commit_paths (commit_id, path, node_id) \
             SELECT $1::bytea, t.path, t.node FROM unnest($2::text[], $3::bytea[]) AS t(path, node)",
            &[&id_bytes, &paths, &targets],
        )
        .await
        .map_err(pg)?;
    }
    for (path, base_node, ours, theirs) in &conflicts {
        let b = |n: &Option<ObjectId>| n.as_ref().map(|n| n.as_bytes().to_vec());
        tx.execute(
            "INSERT INTO jennydb.conflicts (merge_commit, target, path, base_node, ours_node, theirs_node) \
             VALUES ($1::bytea, $2, $3, $4::bytea, $5::bytea, $6::bytea)",
            &[&id_bytes, &target, path, &b(base_node), &b(ours), &b(theirs)],
        )
        .await
        .map_err(pg)?;
    }
    tx.execute(
        "UPDATE jennydb.refs SET commit_id = $2::bytea, updated_at = now() WHERE name = $1",
        &[&target, &id_bytes],
    )
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    Ok(Some(MergeResult {
        outcome: Outcome::Merged,
        head: id,
        conflicts: conflicts.into_iter().map(|c| c.0).collect(),
        new_nodes: new_nodes.len(),
    }))
}

/// Lists conflicts on a target branch with the given status (`open` or `resolved`).
pub async fn conflicts(store: &Store, target: &str, status: &str) -> Result<Vec<Conflict>> {
    let client = store.connection().await?;
    let rows = client
        .query(
            "SELECT id, target, path, base_node::bytea, ours_node::bytea, theirs_node::bytea, status \
             FROM jennydb.conflicts WHERE target = $1 AND status = $2 ORDER BY id",
            &[&target, &status],
        )
        .await
        .map_err(|e| from_pg(&e))?;
    rows.iter()
        .map(|r| {
            Ok(Conflict {
                id: r.get(0),
                target: r.get(1),
                path: r.get(2),
                base_node: opt_id(r.get(3))?,
                ours_node: opt_id(r.get(4))?,
                theirs_node: opt_id(r.get(5))?,
                status: r.get(6),
            })
        })
        .collect()
}

/// Settles a conflict: commits the chosen Node (or `None` to delete the path) to the
/// target and marks the conflict resolved. Needs the right to move the target, so for a
/// protected branch the merger role.
pub async fn resolve_conflict(
    store: &Store,
    conflict_id: i64,
    node: Option<ObjectId>,
    author: &str,
) -> Result<CommitInfo> {
    let pg = |e: tokio_postgres::Error| from_pg(&e);
    let mut client = store.connection().await?;
    let tx = client.transaction().await.map_err(pg)?;
    tx.batch_execute(jennydb_store::WRITER_GUARD)
        .await
        .map_err(pg)?;
    let found = tx
        .query_opt(
            "SELECT target, path, status FROM jennydb.conflicts WHERE id = $1 FOR UPDATE",
            &[&conflict_id],
        )
        .await
        .map_err(pg)?;
    let Some(row) = found else {
        return Err(Error::invalid_argument(
            "conflict_id",
            "there is no such conflict",
        ));
    };
    let (target, path, status): (String, String, String) = (row.get(0), row.get(1), row.get(2));
    if status != "open" {
        return Err(Error::invalid_argument(
            "conflict_id",
            "this conflict is already resolved",
        ));
    }
    if let Some(node) = &node {
        let exists = tx
            .query_opt(
                "SELECT 1 FROM jennydb.nodes WHERE id = $1::bytea",
                &[&node.as_bytes().as_slice()],
            )
            .await
            .map_err(pg)?
            .is_some();
        if !exists {
            return Err(Error::new(
                ErrorCode::NodeNotFound,
                format!("There is no node {node}."),
                "Check the id with jennydb_query.",
            ));
        }
    }
    let locked = tx
        .query_opt(
            "SELECT commit_id::bytea FROM jennydb.refs WHERE name = $1 FOR UPDATE",
            &[&target],
        )
        .await
        .map_err(pg)?;
    let Some(row) = locked else {
        let visible = tx
            .query_opt(
                "SELECT protected FROM jennydb.refs WHERE name = $1",
                &[&target],
            )
            .await
            .map_err(pg)?;
        return Err(match visible {
            None => ref_error(ErrorCode::RefNotFound, &target),
            Some(r) if r.get::<_, bool>(0) => ref_error(ErrorCode::RefProtected, &target),
            Some(_) => ref_error(ErrorCode::PermissionDenied, &target),
        });
    };
    let head = id_of(row.get(0))?;
    let head_bytes = head.as_bytes().as_slice();
    let generation: i64 = tx
        .query_one(
            "SELECT generation FROM jennydb.commits WHERE id = $1::bytea",
            &[&head_bytes],
        )
        .await
        .map_err(pg)?
        .get(0);
    let commit = Commit {
        parents: vec![head],
        adds: Vec::new(),
        retracts: Vec::new(),
        paths: vec![(path.clone(), node)],
        author: author.to_owned(),
        message: Some(format!("resolve conflict on {path}")),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
        generation: generation as u64 + 1,
        idempotency_key: None,
    }
    .canonical()?;
    let body = commit.encode()?;
    let id = jennydb_core::object_id(ObjectType::Commit, &body);
    let id_bytes = id.as_bytes().as_slice();
    let (codec, data) = compress(&body);
    tx.execute(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ($1::bytea, 4, $2, $3, $4)",
        &[&id_bytes, &codec.number(), &(body.len() as i32), &&*data],
    )
    .await
    .map_err(pg)?;
    tx.execute(
        "INSERT INTO jennydb.commits (id, author, message, generation, created_at) \
         VALUES ($1::bytea, $2, $3, $4, 'epoch'::timestamptz + $5 * interval '1 millisecond')",
        &[
            &id_bytes,
            &commit.author,
            &commit.message,
            &(commit.generation as i64),
            &(commit.created_at as f64),
        ],
    )
    .await
    .map_err(pg)?;
    tx.execute(
        "INSERT INTO jennydb.commit_parents (commit_id, ord, parent_id) VALUES ($1::bytea, 0, $2::bytea)",
        &[&id_bytes, &head_bytes],
    )
    .await
    .map_err(pg)?;
    tx.execute(
        "INSERT INTO jennydb.commit_paths (commit_id, path, node_id) VALUES ($1::bytea, $2, $3::bytea)",
        &[&id_bytes, &path, &node.as_ref().map(|n| n.as_bytes().to_vec())],
    )
    .await
    .map_err(pg)?;
    tx.execute(
        "UPDATE jennydb.refs SET commit_id = $2::bytea, updated_at = now() WHERE name = $1",
        &[&target, &id_bytes],
    )
    .await
    .map_err(pg)?;
    tx.execute(
        "UPDATE jennydb.conflicts SET status = 'resolved', resolved_by = $2, resolved_at = now() WHERE id = $1",
        &[&conflict_id, &author],
    )
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    Ok(CommitInfo {
        id,
        parents: commit.parents,
        author: commit.author,
        message: commit.message,
        generation: commit.generation,
        created_at_ms: commit.created_at,
    })
}

/// A gate made from a closure; handy in tests and for simple in-process checks.
pub struct FnGate<F> {
    name: String,
    check: F,
}

impl<F> FnGate<F>
where
    F: Fn(&[NodeInfo]) -> Verdict + Send + Sync,
{
    pub fn new(name: impl Into<String>, check: F) -> Self {
        FnGate {
            name: name.into(),
            check,
        }
    }
}

impl<F> Gate for FnGate<F>
where
    F: Fn(&[NodeInfo]) -> Verdict + Send + Sync,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn check<'a>(
        &'a self,
        nodes: &'a [NodeInfo],
    ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'a>> {
        Box::pin(async move { (self.check)(nodes) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_parsing_and_prefix_matching() {
        let p = Policy::from_json(r#"{"default": "fail", "paths": {"plan/": "lww", "plan/final/": "ours", "config/": "theirs"}, "no_ff": true}"#).unwrap();
        assert!(p.no_ff);
        assert_eq!(p.rule_for("plan/current"), Rule::Lww);
        assert_eq!(
            p.rule_for("plan/final/v1"),
            Rule::Ours,
            "the longest prefix wins"
        );
        assert_eq!(p.rule_for("config/x"), Rule::Theirs);
        assert_eq!(p.rule_for("notes/x"), Rule::Fail);
        assert_eq!(Policy::from_json("{}").unwrap(), Policy::default());
        assert_eq!(Policy::default().rule_for("anything"), Rule::Fail);
        for bad in [
            "[]",
            "not json",
            r#"{"default": "maybe"}"#,
            r#"{"paths": {"a": 1}}"#,
            r#"{"extra": 1}"#,
            r#"{"no_ff": "yes"}"#,
        ] {
            assert_eq!(
                Policy::from_json(bad).unwrap_err().code,
                ErrorCode::InvalidArgument,
                "{bad}"
            );
        }
    }

    #[test]
    fn gate_rejection_follows_the_hint_template() {
        let verdict = Verdict {
            pass: false,
            reason: "proof does not check".into(),
            node: Some(ObjectId::from_bytes([0xab; 32])),
        };
        let e = gate_rejected("lean", &verdict);
        assert_eq!(e.code, ErrorCode::GateRejected);
        assert_eq!(
            e.hint,
            "Gate 'lean' rejected abababababab: proof does not check. Fix it on your branch and submit again."
        );
        let e = gate_rejected("lint", &Verdict::reject("too long"));
        assert_eq!(
            e.hint,
            "Gate 'lint' rejected the change: too long. Fix it on your branch and submit again."
        );
    }
}
