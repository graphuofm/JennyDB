//! PyO3 bindings for JennyDB (SPEC section 7).
//!
//! This module is the private half of the Python package: `jennydb/__init__.py` is the
//! public API, with the dataclasses, the exception classes and the docstrings. The
//! boundary between the two is deliberately plain: arguments are strings, bytes and
//! numbers, results are JSON text (or bytes for content). That keeps this file a thin
//! layer over `jennydb-store` and `jennydb-merge`, where every method lives.
//!
//! Every call releases the GIL and runs on the database's own Tokio runtime, so a
//! `Database` can be used from many Python threads at once.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use jennydb_core::{Error, ErrorCode, NodeInput, ObjectId, PreparedNode, prepare_node};
use jennydb_merge::{Gate, Policy, Verdict};
use jennydb_store::{
    AccessRule, CommitInfo, CommitRequest, Identity, InitOptions, Lease, NodeFilter, NodeInfo,
    Principal, RefInfo, Store,
};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use serde_json::{Value, json};

/// The most content one read assembles (1 GiB). Deduplicated storage can describe very
/// large content with very little data, so reads are bounded.
const MAX_READ_BYTES: u64 = 1 << 30;

// ---------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------

/// A JennyDB error as the Python exception for its code (`jennydb.RefConflict`, ...).
/// The classes are defined in Python, in `jennydb._errors`.
fn raise(py: Python<'_>, e: &Error) -> PyErr {
    let made = py
        .import("jennydb._errors")
        .and_then(|module| module.getattr("from_code"))
        .and_then(|make| make.call1((e.code.as_str(), e.message.as_str(), e.hint.as_str())));
    match made {
        Ok(exception) => PyErr::from_value(exception),
        Err(import_error) => import_error,
    }
}

fn bad(field: &str, reason: impl std::fmt::Display) -> Error {
    Error::invalid_argument(field, reason)
}

fn internal(what: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorCode::Internal,
        format!("{what}."),
        "Unexpected error. Report it; retrying may not help.",
    )
}

// ---------------------------------------------------------------------------------------
// JSON shapes (the fields of SPEC 7.2; times are Unix milliseconds)
// ---------------------------------------------------------------------------------------

fn node_json(n: &NodeInfo) -> Value {
    json!({
        "id": n.id.to_hex(),
        "kind": n.kind,
        "content_type": n.content_type,
        "size": n.size,
        "attrs": serde_json::from_str::<Value>(&n.attrs).unwrap_or_else(|_| json!({})),
        "derived_from": n.derived_from.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
        "canonical_key": n.canonical_key.map(|k| k.to_hex()),
        "preview": n.preview,
        "created_at_ms": n.created_at_ms,
    })
}

fn commit_json(c: &CommitInfo) -> Value {
    json!({
        "id": c.id.to_hex(),
        "parents": c.parents.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
        "author": c.author,
        "message": c.message,
        "generation": c.generation,
        "created_at_ms": c.created_at_ms,
    })
}

fn ref_json(r: &RefInfo) -> Value {
    json!({
        "name": r.name,
        "commit_id": r.commit_id.to_hex(),
        "kind": r.kind,
        "protected": r.protected,
        "owner": r.owner,
        "expires_at_ms": r.expires_at_ms,
        "updated_at_ms": r.updated_at_ms,
    })
}

fn lease_json(l: &Lease) -> Value {
    json!({ "key": l.key, "holder": l.holder, "expires_at_ms": l.expires_at_ms })
}

fn request_json(r: &jennydb_merge::MergeRequest) -> Value {
    json!({
        "id": r.id,
        "source": r.source,
        "target": r.target,
        "status": r.status,
        "result_commit": r.result_commit.map(|c| c.to_hex()),
        "error_code": r.error_code,
        "error_detail": r.error_detail,
    })
}

fn rule_json(r: &AccessRule) -> Value {
    json!({
        "id": r.id,
        "role": r.grantee,
        "action": r.action,
        "pattern": r.pattern,
        "note": r.note,
        "granted_by": r.granted_by,
        "granted_at_ms": r.granted_at_ms,
        "revoked_by": r.revoked_by,
        "revoked_at_ms": r.revoked_at_ms,
    })
}

fn principal_json(p: &Principal) -> Value {
    json!({
        "role": p.role,
        "name": p.display_name,
        "kind": p.kind,
        "contact": p.contact,
        "responsible": p.responsible,
        "updated_by": p.updated_by,
        "updated_at_ms": p.updated_at_ms,
    })
}

fn opt_hex(id: Option<&ObjectId>) -> Value {
    id.map_or(Value::Null, |i| Value::String(i.to_hex()))
}

// ---------------------------------------------------------------------------------------
// Gates written in Python
// ---------------------------------------------------------------------------------------

/// A Python object with `name` and `check_json(nodes_json) -> str`, where the result is
/// the JSON text `[passed, reason]`. The Python package wraps the user's gate
/// (`check(nodes) -> (bool, str)`, SPEC 7.3) in such an object.
struct PyGate {
    name: String,
    object: Arc<Py<PyAny>>,
}

impl Gate for PyGate {
    fn name(&self) -> &str {
        &self.name
    }

    fn check<'a>(
        &'a self,
        nodes: &'a [NodeInfo],
    ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'a>> {
        let nodes = Value::Array(nodes.iter().map(node_json).collect()).to_string();
        let object = Arc::clone(&self.object);
        Box::pin(async move {
            // The gate runs Python code: on a blocking thread, holding the GIL only there.
            let outcome = tokio::task::spawn_blocking(move || {
                Python::attach(|py| -> Result<(bool, String), String> {
                    let text: String = object
                        .bind(py)
                        .call_method1("check_json", (nodes,))
                        .and_then(|result| result.extract())
                        .map_err(|e| format!("the gate raised {e}"))?;
                    serde_json::from_str::<(bool, String)>(&text)
                        .map_err(|_| "the gate did not return (passed, reason)".to_owned())
                })
            })
            .await;
            match outcome {
                Ok(Ok((true, _))) => Verdict::pass(),
                Ok(Ok((false, reason))) => Verdict::reject(reason),
                Ok(Err(problem)) => Verdict::reject(problem),
                Err(_) => Verdict::reject("the gate crashed"),
            }
        })
    }
}

// ---------------------------------------------------------------------------------------
// The buffer of a Branch
// ---------------------------------------------------------------------------------------

/// Nodes prepared by `Branch.put` and not yet committed.
#[pyclass(module = "jennydb._native")]
#[derive(Default)]
struct Buffer {
    nodes: Mutex<Vec<PreparedNode>>,
}

#[pymethods]
impl Buffer {
    #[new]
    fn new() -> Buffer {
        Buffer::default()
    }

    fn clear(&self) {
        self.lock().clear();
    }

    fn __len__(&self) -> usize {
        self.lock().len()
    }
}

impl Buffer {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<PreparedNode>> {
        self.nodes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// ---------------------------------------------------------------------------------------
// The database
// ---------------------------------------------------------------------------------------

struct Inner {
    runtime: tokio::runtime::Runtime,
    store: Store,
    who: Identity,
}

#[pyclass(module = "jennydb._native")]
struct Database {
    inner: Arc<Inner>,
}

fn runtime() -> Result<tokio::runtime::Runtime, Error> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("jennydb")
        .enable_all()
        .build()
        .map_err(|e| internal(format_args!("Could not start the runtime: {e}")))
}

impl Database {
    /// Runs `work` on the runtime with the GIL released, and turns a JennyDB error into
    /// its Python exception.
    fn run<T, F, Fut>(&self, py: Python<'_>, work: F) -> PyResult<T>
    where
        T: Send,
        F: FnOnce(Arc<Inner>) -> Fut + Send,
        Fut: Future<Output = Result<T, Error>> + Send,
    {
        let inner = Arc::clone(&self.inner);
        let result = py.detach(move || {
            let runtime_owner = Arc::clone(&inner);
            runtime_owner.runtime.block_on(work(inner))
        });
        result.map_err(|e| raise(py, &e))
    }
}

/// A Node id: 64 hexadecimal digits without asking the database, or a prefix of at
/// least 8, looked up.
async fn node_id(store: &Store, text: &str) -> Result<ObjectId, Error> {
    match ObjectId::from_hex(text) {
        Some(id) => Ok(id),
        None => store.resolve_node(text).await,
    }
}

fn policy_from(text: Option<&str>) -> Result<Option<Policy>, Error> {
    text.map(Policy::from_json).transpose()
}

#[pymethods]
impl Database {
    /// Connects, checks that the schema is there and compatible.
    #[staticmethod]
    #[pyo3(signature = (url, agent, model=None, session=None))]
    fn connect(
        py: Python<'_>,
        url: String,
        agent: String,
        model: Option<String>,
        session: Option<String>,
    ) -> PyResult<Database> {
        let opened = py.detach(move || -> Result<Database, Error> {
            let runtime = runtime()?;
            let store = runtime.block_on(async {
                let store = Store::connect(&url).await?;
                store.ensure_ready().await?;
                Ok::<Store, Error>(store)
            })?;
            Ok(Database {
                inner: Arc::new(Inner {
                    runtime,
                    store,
                    who: Identity {
                        agent,
                        model,
                        session,
                    },
                }),
            })
        });
        opened.map_err(|e| raise(py, &e))
    }

    #[getter]
    fn agent(&self) -> String {
        self.inner.who.agent.clone()
    }

    // ---- branches ----------------------------------------------------------------------

    #[pyo3(signature = (name, from_, ttl_days=None))]
    fn create_branch(
        &self,
        py: Python<'_>,
        name: String,
        from_: String,
        ttl_days: Option<u32>,
    ) -> PyResult<String> {
        self.run(py, |db| async move {
            let (branch, created) = db.store.create_branch(&name, &from_, ttl_days).await?;
            Ok(json!({ "ref": ref_json(&branch), "created": created }).to_string())
        })
    }

    fn get_ref(&self, py: Python<'_>, name: String) -> PyResult<String> {
        self.run(py, |db| async move {
            Ok(ref_json(&db.store.get_ref(&name).await?).to_string())
        })
    }

    #[pyo3(signature = (prefix, limit, cursor=None))]
    fn list_refs(
        &self,
        py: Python<'_>,
        prefix: Option<String>,
        limit: usize,
        cursor: Option<String>,
    ) -> PyResult<String> {
        self.run(py, |db| async move {
            let page = db
                .store
                .list_refs(prefix.as_deref(), limit, cursor.as_deref())
                .await?;
            Ok(json!({
                "items": page.items.iter().map(ref_json).collect::<Vec<_>>(),
                "next_cursor": page.next_cursor,
            })
            .to_string())
        })
    }

    fn delete_branch(&self, py: Python<'_>, name: String) -> PyResult<()> {
        self.run(py, |db| async move { db.store.delete_branch(&name).await })
    }

    // ---- writing -----------------------------------------------------------------------

    /// Prepares one Node and adds it to `buffer`. Returns its id. The database is only
    /// asked when a source is given as a prefix.
    #[pyo3(signature = (buffer, kind, content, content_type, attrs, derived_from, ordered, canonical_key, split_json))]
    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        py: Python<'_>,
        buffer: PyRef<'_, Buffer>,
        kind: String,
        content: Option<Vec<u8>>,
        content_type: Option<String>,
        attrs: Option<String>,
        derived_from: Vec<String>,
        ordered: bool,
        canonical_key: Option<String>,
        split_json: bool,
    ) -> PyResult<String> {
        let prepared = self.run(py, |db| async move {
            let mut sources = Vec::with_capacity(derived_from.len());
            for source in &derived_from {
                sources.push(node_id(&db.store, source).await?);
            }
            let canonical_key = match &canonical_key {
                None => None,
                Some(text) => Some(ObjectId::from_hex(text).ok_or_else(|| {
                    bad("canonical_key", "must be an id of 64 hexadecimal digits")
                })?),
            };
            prepare_node(&NodeInput {
                kind: &kind,
                content: content.as_deref(),
                content_type: content_type.as_deref(),
                attrs: attrs.as_deref(),
                derived_from: &sources,
                ordered,
                canonical_key,
                split_json,
            })
        })?;
        let id = prepared.id.to_hex();
        buffer.lock().push(prepared);
        Ok(id)
    }

    /// Prepares a link Node (SPEC A.15) and adds it to `buffer`. Returns its id.
    #[pyo3(signature = (buffer, from, to, relation, note=None))]
    fn link(
        &self,
        py: Python<'_>,
        buffer: PyRef<'_, Buffer>,
        from: String,
        to: String,
        relation: String,
        note: Option<String>,
    ) -> PyResult<String> {
        let prepared = self.run(py, |db| async move {
            jennydb_core::link::check_relation(&relation)?;
            let from = node_id(&db.store, &from).await?;
            let to = node_id(&db.store, &to).await?;
            jennydb_core::prepare_link(from, to, &relation, note.as_deref())
        })?;
        let id = prepared.id.to_hex();
        buffer.lock().push(prepared);
        Ok(id)
    }

    /// Resolves a Node id or prefix to the full id.
    fn resolve_node(&self, py: Python<'_>, id: String) -> PyResult<String> {
        self.run(py, |db| async move {
            Ok(db.store.resolve_node(&id).await?.to_hex())
        })
    }

    /// Writes the buffered Nodes and commits them with the retractions and path
    /// changes. `paths` is JSON text: `[[path, node id or null], ...]`. The buffer is
    /// emptied only when the commit succeeded, so a failed commit can be retried.
    #[pyo3(signature = (branch, buffer, retracts, paths, message=None, idempotency_key=None))]
    #[allow(clippy::too_many_arguments)]
    fn commit(
        &self,
        py: Python<'_>,
        branch: String,
        buffer: PyRef<'_, Buffer>,
        retracts: Vec<String>,
        paths: String,
        message: Option<String>,
        idempotency_key: Option<String>,
    ) -> PyResult<String> {
        let nodes: Vec<PreparedNode> = buffer.lock().clone();
        let sent = nodes.len();
        let committed = self.run(py, |db| async move {
            let paths: Vec<(String, Option<String>)> = serde_json::from_str(&paths)
                .map_err(|e| bad("paths", format_args!("is not valid ({e})")))?;
            let mut path_changes = Vec::with_capacity(paths.len());
            for (path, target) in paths {
                let target = match target {
                    None => None,
                    Some(id) => Some(node_id(&db.store, &id).await?),
                };
                path_changes.push((path, target));
            }
            let mut retracted = Vec::with_capacity(retracts.len());
            for id in &retracts {
                retracted.push(node_id(&db.store, id).await?);
            }
            // Before uploading anything: a commit that cannot succeed should not leave
            // data behind for the garbage collector.
            db.store.check_committable(&branch).await?;
            db.store.write_nodes(&nodes).await?;
            let adds: Vec<ObjectId> = nodes.iter().map(|n| n.id).collect();
            let commit = db
                .store
                .commit(
                    &db.who,
                    &CommitRequest {
                        branch: &branch,
                        adds: &adds,
                        retracts: &retracted,
                        paths: &path_changes,
                        message: message.as_deref(),
                        idempotency_key: idempotency_key.as_deref(),
                        ..Default::default()
                    },
                )
                .await?;
            Ok(commit_json(&commit).to_string())
        })?;
        // Only what was committed leaves the buffer: a node put meanwhile stays for the
        // next commit.
        let mut buffered = buffer.lock();
        let sent = sent.min(buffered.len());
        buffered.drain(..sent);
        Ok(committed)
    }

    // ---- reading -----------------------------------------------------------------------

    fn node_info(&self, py: Python<'_>, id: String) -> PyResult<String> {
        self.run(py, |db| async move {
            let id = db.store.resolve_node(&id).await?;
            Ok(node_json(&db.store.node_info(&id).await?).to_string())
        })
    }

    /// The content of a Node as bytes, or `None` if it has none.
    fn read<'py>(&self, py: Python<'py>, id: String) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let content = self.run(py, |db| async move {
            let id = db.store.resolve_node(&id).await?;
            db.store.read_node_content(&id, MAX_READ_BYTES).await
        })?;
        Ok(content.map(|bytes| PyBytes::new(py, &bytes)))
    }

    #[pyo3(signature = (reference, kind, where_attrs, limit, cursor=None))]
    fn nodes(
        &self,
        py: Python<'_>,
        reference: String,
        kind: Option<String>,
        where_attrs: Option<String>,
        limit: usize,
        cursor: Option<String>,
    ) -> PyResult<String> {
        self.run(py, |db| async move {
            let filter = NodeFilter {
                kind: kind.as_deref(),
                where_attrs: where_attrs.as_deref(),
                ..Default::default()
            };
            let page = db
                .store
                .nodes(&reference, &filter, limit, cursor.as_deref())
                .await?;
            Ok(json!({
                "items": page.items.iter().map(node_json).collect::<Vec<_>>(),
                "next_cursor": page.next_cursor,
            })
            .to_string())
        })
    }

    /// The Node a path points at on a ref, as JSON, or `null`.
    fn path(&self, py: Python<'_>, reference: String, path: String) -> PyResult<String> {
        self.run(py, |db| async move {
            Ok(match db.store.path(&reference, &path).await? {
                None => Value::Null,
                Some(id) => node_json(&db.store.node_info(&id).await?),
            }
            .to_string())
        })
    }

    /// The commit a ref (or commit id) points at.
    fn head(&self, py: Python<'_>, reference: String) -> PyResult<String> {
        self.run(py, |db| async move {
            let id = db.store.resolve_commit(&reference).await?;
            Ok(commit_json(&db.store.get_commit(&id).await?).to_string())
        })
    }

    fn log(&self, py: Python<'_>, reference: String, limit: usize) -> PyResult<String> {
        self.run(py, |db| async move {
            let commits = db.store.log(&reference, limit).await?;
            Ok(Value::Array(commits.iter().map(commit_json).collect()).to_string())
        })
    }

    fn diff(&self, py: Python<'_>, a: String, b: String) -> PyResult<String> {
        self.run(py, |db| async move {
            let diff = db.store.diff(&a, &b).await?;
            Ok(json!({
                "only_in_a": diff.only_in_a.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
                "only_in_b": diff.only_in_b.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
                "path_changes": diff
                    .path_changes
                    .iter()
                    .map(|(path, x, y)| json!([path, opt_hex(x.as_ref()), opt_hex(y.as_ref())]))
                    .collect::<Vec<_>>(),
            })
            .to_string())
        })
    }

    fn derivation(&self, py: Python<'_>, id: String, depth: u32) -> PyResult<String> {
        self.run(py, |db| async move {
            let id = db.store.resolve_node(&id).await?;
            let tree = db.store.derivation(&id, depth).await?;
            Ok(Value::Array(
                tree.iter()
                    .map(|(node, level)| json!([node_json(node), level]))
                    .collect(),
            )
            .to_string())
        })
    }

    fn impact(
        &self,
        py: Python<'_>,
        id: String,
        reference: String,
        depth: u32,
        limit: usize,
    ) -> PyResult<String> {
        self.run(py, |db| async move {
            let id = db.store.resolve_node(&id).await?;
            let impact = db
                .store
                .impact(&reference, &id, depth.max(1), limit.max(1))
                .await?;
            let mut ids: Vec<ObjectId> = impact.items.iter().map(|i| i.info.id).collect();
            ids.push(id);
            let attestations = db.store.attestations(&ids).await?;
            let authors = |id: &ObjectId| -> Vec<String> {
                let mut names: Vec<String> = attestations
                    .iter()
                    .filter(|a| a.node_id == *id)
                    .map(|a| a.agent.clone())
                    .collect();
                names.dedup();
                names
            };
            Ok(json!({
                "node": node_json(&impact.node),
                "authors": authors(&impact.node.id),
                "items": impact.items.iter().map(|i| json!({
                    "node": node_json(&i.info),
                    "depth": i.depth,
                    "on_ref": i.on_ref,
                    "replaced": i.replaced,
                    "link": i.link.as_ref().map(|l| json!({
                        "relation": l.relation,
                        "from": l.from.to_hex(),
                        "to": l.to.to_hex(),
                    })),
                    "authors": authors(&i.info.id),
                })).collect::<Vec<_>>(),
                "total": impact.total,
            })
            .to_string())
        })
    }

    fn stats(&self, py: Python<'_>) -> PyResult<String> {
        self.run(py, |db| async move {
            let s = db.store.stats().await?;
            Ok(json!({
                "produced_bytes": s.produced_bytes,
                "stored_bytes": s.stored_bytes,
                "dedup_ratio": s.dedup_ratio,
                "objects": s.objects,
                "nodes": s.nodes,
                "commits": s.commits,
                "refs": s.refs,
            })
            .to_string())
        })
    }

    // ---- merging -----------------------------------------------------------------------

    #[pyo3(signature = (source, into, policy=None))]
    fn merge_request(
        &self,
        py: Python<'_>,
        source: String,
        into: String,
        policy: Option<String>,
    ) -> PyResult<String> {
        self.run(py, |db| async move {
            let policy = policy_from(policy.as_deref())?;
            let request =
                jennydb_merge::enqueue(&db.store, &source, &into, policy.as_ref(), &db.who.agent)
                    .await?;
            Ok(request_json(&request).to_string())
        })
    }

    fn merge_status(&self, py: Python<'_>, request_id: i64) -> PyResult<String> {
        self.run(py, |db| async move {
            let request = jennydb_merge::request_status(&db.store, request_id).await?;
            Ok(request_json(&request).to_string())
        })
    }

    /// Merges now. `gates` are objects with `name` and `check_json` (see [`PyGate`]).
    /// Returns the commit the target is at afterwards.
    #[pyo3(signature = (source, into, policy, gates))]
    fn merge(
        &self,
        py: Python<'_>,
        source: String,
        into: String,
        policy: Option<String>,
        gates: Vec<Py<PyAny>>,
    ) -> PyResult<String> {
        let mut wrapped = Vec::with_capacity(gates.len());
        for gate in gates {
            let name: String = gate.bind(py).getattr("name")?.extract()?;
            wrapped.push(PyGate {
                name,
                object: Arc::new(gate),
            });
        }
        self.run(py, |db| async move {
            let policy = policy_from(policy.as_deref())?.unwrap_or_default();
            let source_commit = db.store.resolve_commit(&source).await?;
            let gate_refs: Vec<&dyn Gate> = wrapped.iter().map(|g| g as &dyn Gate).collect();
            let result = jennydb_merge::merge(
                &db.store,
                &source_commit,
                &source,
                &into,
                &policy,
                &gate_refs,
                &db.who.agent,
            )
            .await?;
            Ok(commit_json(&db.store.get_commit(&result.head).await?).to_string())
        })
    }

    fn conflicts(&self, py: Python<'_>, target: String, status: String) -> PyResult<String> {
        self.run(py, |db| async move {
            if !["open", "resolved"].contains(&status.as_str()) {
                return Err(bad("status", "must be open or resolved"));
            }
            let found = jennydb_merge::conflicts(&db.store, &target, &status).await?;
            Ok(Value::Array(
                found
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "target": c.target,
                            "path": c.path,
                            "base_node": opt_hex(c.base_node.as_ref()),
                            "ours_node": opt_hex(c.ours_node.as_ref()),
                            "theirs_node": opt_hex(c.theirs_node.as_ref()),
                            "status": c.status,
                        })
                    })
                    .collect(),
            )
            .to_string())
        })
    }

    #[pyo3(signature = (conflict_id, node=None))]
    fn resolve_conflict(
        &self,
        py: Python<'_>,
        conflict_id: i64,
        node: Option<String>,
    ) -> PyResult<String> {
        self.run(py, |db| async move {
            let chosen = match &node {
                None => None,
                Some(id) => Some(db.store.resolve_node(id).await?),
            };
            let commit =
                jennydb_merge::resolve_conflict(&db.store, conflict_id, chosen, &db.who.agent)
                    .await?;
            Ok(commit_json(&commit).to_string())
        })
    }

    // ---- coordination ------------------------------------------------------------------

    /// The lease as JSON, or `null` when someone else holds the key.
    fn claim(&self, py: Python<'_>, key: String, ttl_seconds: u32) -> PyResult<String> {
        self.run(py, |db| async move {
            let lease = db.store.claim(&key, &db.who.agent, ttl_seconds).await?;
            Ok(lease.as_ref().map_or(Value::Null, lease_json).to_string())
        })
    }

    /// Like `claim`, but `LEASE_HELD` when someone else holds the key.
    fn claim_or_fail(&self, py: Python<'_>, key: String, ttl_seconds: u32) -> PyResult<String> {
        self.run(py, |db| async move {
            let lease = db
                .store
                .claim_or_fail(&key, &db.who.agent, ttl_seconds)
                .await?;
            Ok(lease_json(&lease).to_string())
        })
    }

    fn release(&self, py: Python<'_>, key: String) -> PyResult<bool> {
        self.run(py, |db| async move {
            db.store.release(&key, &db.who.agent).await
        })
    }

    /// `[value, version]` as JSON, or `null` when the key is not set.
    fn kv_get(&self, py: Python<'_>, key: String) -> PyResult<String> {
        self.run(py, |db| async move {
            Ok(match db.store.kv_get(&key).await? {
                None => "null".to_owned(),
                // The value is JSON text already.
                Some((value, version)) => format!("[{value},{version}]"),
            })
        })
    }

    fn kv_set(
        &self,
        py: Python<'_>,
        key: String,
        value: String,
        expected_version: i64,
    ) -> PyResult<i64> {
        self.run(py, |db| async move {
            db.store
                .kv_set(&key, &value, expected_version, &db.who.agent)
                .await
        })
    }

    // ---- access (SPEC A.16, A.20) ------------------------------------------------------

    // SPEC-GAP: section 7.1 has no methods for access rules and principals. They are the
    // store's methods under the store's names, and results have the fields that
    // `jennydb access --json` prints.

    fn access_rules(&self, py: Python<'_>, include_revoked: bool) -> PyResult<String> {
        self.run(py, |db| async move {
            let rules = db.store.access_rules(include_revoked).await?;
            Ok(Value::Array(rules.iter().map(rule_json).collect()).to_string())
        })
    }

    #[pyo3(signature = (role, action, pattern, note=None))]
    fn grant_access(
        &self,
        py: Python<'_>,
        role: String,
        action: String,
        pattern: String,
        note: Option<String>,
    ) -> PyResult<String> {
        self.run(py, |db| async move {
            let rule = db
                .store
                .grant_access(&role, &action, &pattern, note.as_deref())
                .await?;
            Ok(rule_json(&rule).to_string())
        })
    }

    fn revoke_access(&self, py: Python<'_>, rule_id: i64) -> PyResult<String> {
        self.run(py, |db| async move {
            Ok(rule_json(&db.store.revoke_access(rule_id).await?).to_string())
        })
    }

    fn allowed(
        &self,
        py: Python<'_>,
        role: String,
        action: String,
        name: String,
    ) -> PyResult<bool> {
        self.run(py, |db| async move {
            db.store.allowed(&role, &action, &name).await
        })
    }

    fn principals(&self, py: Python<'_>) -> PyResult<String> {
        self.run(py, |db| async move {
            let principals = db.store.principals().await?;
            Ok(Value::Array(principals.iter().map(principal_json).collect()).to_string())
        })
    }

    #[pyo3(signature = (role, name, kind, contact=None, responsible=None))]
    fn set_principal(
        &self,
        py: Python<'_>,
        role: String,
        name: String,
        kind: String,
        contact: Option<String>,
        responsible: Option<String>,
    ) -> PyResult<String> {
        self.run(py, |db| async move {
            let principal = db
                .store
                .set_principal(
                    &role,
                    &name,
                    &kind,
                    contact.as_deref(),
                    responsible.as_deref(),
                )
                .await?;
            Ok(principal_json(&principal).to_string())
        })
    }

    fn remove_principal(&self, py: Python<'_>, role: String) -> PyResult<bool> {
        self.run(
            py,
            |db| async move { db.store.remove_principal(&role).await },
        )
    }
}

/// `jennydb init` for a fresh database. Not part of the public Python API (SPEC 7.1 has
/// no such method; installations are made with the command line): the Python tests use
/// it to prepare their database.
#[pyfunction]
#[pyo3(signature = (url, no_roles=false))]
fn _init(py: Python<'_>, url: String, no_roles: bool) -> PyResult<()> {
    let done = py.detach(move || -> Result<(), Error> {
        runtime()?.block_on(async {
            let store = Store::connect(&url).await?;
            store.init(InitOptions { no_roles }).await?;
            Ok(())
        })
    });
    done.map_err(|e| raise(py, &e))
}

/// The `jennydb` command line, for the `jennydb` command of the Python package
/// (`jennydb/_cli.py`). `args` are the arguments of the process, program name first.
/// Returns the exit code; `--help` and usage errors end the process, as in the binary.
#[pyfunction]
fn _cli(py: Python<'_>, args: Vec<std::ffi::OsString>) -> u8 {
    py.detach(move || jennydb_cli::run_cli(args))
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("FORMAT_VERSION", jennydb_core::FORMAT_VERSION)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_class::<Database>()?;
    m.add_class::<Buffer>()?;
    m.add_function(wrap_pyfunction!(_init, m)?)?;
    m.add_function(wrap_pyfunction!(_cli, m)?)?;
    Ok(())
}
