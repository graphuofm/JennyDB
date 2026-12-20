//! T10: the merge queue, its worker, and external gate commands, on a real Postgres.

use std::collections::BTreeSet;
use std::time::Duration;

use jennydb_merge::{
    CommandGate, GateConfig, Policy, Rule, Worker, WorkerConfig, conflicts, enqueue,
    request_report, request_status,
};
use jennydb_store::core::{ErrorCode, NodeInput, ObjectId, prepare_node};
use jennydb_store::testing::TestDb;
use jennydb_store::{CommitRequest, Identity, InitOptions, NodeFilter, Store};

struct World {
    db: TestDb,
    admin: Store,
    /// An ordinary agent.
    agent: Store,
    agent_role: String,
    /// The merge worker's connection (merger role).
    merger: Store,
}

async fn world() -> Option<World> {
    let mut db = TestDb::create().await?;
    let admin = db.store().await;
    admin.init(InitOptions::default()).await.unwrap();
    let agent_role = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let merger_role = db
        .create_login_role("jdb_worker", "IN ROLE jennydb_merger")
        .await;
    let agent = db.store_as(&agent_role).await;
    let merger = db.store_as(&merger_role).await;
    Some(World {
        db,
        admin,
        agent,
        agent_role,
        merger,
    })
}

fn who(agent: &str) -> Identity {
    Identity {
        agent: agent.to_owned(),
        model: None,
        session: None,
    }
}

/// Creates a branch from `from` with one new fact on it; returns the fact.
async fn branch_with_fact(
    store: &Store,
    branch: &str,
    from: &str,
    text: &str,
    paths: &[(&str, bool)],
) -> ObjectId {
    let node = prepare_node(&NodeInput {
        content: Some(text.as_bytes()),
        content_type: Some("text/plain"),
        ..NodeInput::new("fact")
    })
    .unwrap();
    store
        .write_nodes(std::slice::from_ref(&node))
        .await
        .unwrap();
    store.create_branch(branch, from, None).await.unwrap();
    let paths: Vec<(String, Option<ObjectId>)> = paths
        .iter()
        .map(|(p, set)| ((*p).to_owned(), set.then_some(node.id)))
        .collect();
    store
        .commit(
            &who("agent"),
            &CommitRequest {
                branch,
                adds: &[node.id],
                paths: &paths,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    node.id
}

async fn visible(store: &Store, name: &str) -> BTreeSet<ObjectId> {
    store
        .nodes(name, &NodeFilter::default(), 500, None)
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|n| n.id)
        .collect()
}

fn quick(config: WorkerConfig) -> WorkerConfig {
    WorkerConfig {
        idle: Duration::from_millis(20),
        ..config
    }
}

/// Runs workers until the queue is empty.
async fn drain(worker: &Worker) {
    while worker.run_once().await.unwrap().is_some() {}
}

fn gate(target: &str, command: &str, timeout_seconds: Option<u64>) -> GateConfig {
    GateConfig {
        target: Some(target.to_owned()),
        gate: CommandGate::new(command, timeout_seconds.map(Duration::from_secs)).unwrap(),
    }
}

#[tokio::test]
async fn twenty_concurrent_requests_into_main_are_all_merged() {
    // T10 acceptance.
    let Some(w) = world().await else { return };
    let mut facts = BTreeSet::new();
    for i in 0..20 {
        facts.insert(
            branch_with_fact(
                &w.agent,
                &format!("agents/a/t{i}"),
                "main",
                &format!("result {i}"),
                &[],
            )
            .await,
        );
    }
    // All twenty agents submit at once, while three workers are already running.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut workers = Vec::new();
    for _ in 0..3 {
        let worker = Worker::new(w.merger.clone(), quick(WorkerConfig::default()));
        let mut stop = stop_rx.clone();
        workers.push(tokio::spawn(async move {
            worker
                .run(async move {
                    while !*stop.borrow_and_update() {
                        if stop.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await;
        }));
    }
    let mut submissions = Vec::new();
    for i in 0..20 {
        let agent = w.agent.clone();
        submissions.push(tokio::spawn(async move {
            enqueue(&agent, &format!("agents/a/t{i}"), "main", None, "a")
                .await
                .unwrap()
                .id
        }));
    }
    let mut ids = Vec::new();
    for s in submissions {
        ids.push(s.await.unwrap());
    }
    // Wait for the workers to finish every request.
    for _ in 0..600 {
        let open: i64 = w
            .db
            .query("SELECT count(*) FROM jennydb.merge_queue WHERE status IN ('queued', 'running')")
            .await[0]
            .get(0);
        if open == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop_tx.send(true).unwrap();
    for worker in workers {
        worker.await.unwrap();
    }

    for id in &ids {
        let request = request_status(&w.agent, *id).await.unwrap();
        assert_eq!(request.status, "done", "{request:?}");
        assert!(request.result_commit.is_some() && request.error_code.is_none());
    }
    assert_eq!(
        visible(&w.admin, "main").await,
        facts,
        "every result reached main"
    );
    let attempts: i32 =
        w.db.query("SELECT max(attempts) FROM jennydb.merge_queue")
            .await[0]
            .get(0);
    assert_eq!(attempts, 1, "each request was processed once");
    assert!(w.admin.verify_audit_log().await.unwrap().intact());
    w.db.drop().await;
}

#[tokio::test]
async fn gate_rejections_and_timeouts_are_recorded() {
    // T10 acceptance: a gate that rejects, and a gate that times out, both end as
    // GATE_REJECTED on the request.
    let Some(w) = world().await else { return };
    let fact = branch_with_fact(&w.agent, "agents/a/work", "main", "sorry", &[]).await;
    let before = w.admin.get_ref("main").await.unwrap().commit_id;

    // The gate reads every node line and rejects when a preview says "sorry".
    let reject = r#"sh -c "if grep -q '\"preview\":\"sorry\"'; then echo '{\"pass\": false, \"reason\": \"unfinished proof\"}'; else echo '{\"pass\": true, \"reason\": \"\"}'; fi""#;
    let rejecting = Worker::new(
        w.merger.clone(),
        quick(WorkerConfig {
            gates: vec![gate("main", reject, None)],
            ..Default::default()
        }),
    );
    let first = enqueue(&w.agent, "agents/a/work", "main", None, "a")
        .await
        .unwrap();
    assert_eq!(first.status, "queued");
    drain(&rejecting).await;
    let request = request_status(&w.agent, first.id).await.unwrap();
    assert_eq!(
        (request.status.as_str(), request.error_code.as_deref()),
        ("failed", Some("GATE_REJECTED"))
    );
    let detail = request.error_detail.unwrap();
    assert!(
        detail.contains("unfinished proof")
            && detail.ends_with("Fix it on your branch and submit again."),
        "{detail}"
    );
    assert_eq!(request.result_commit, None);

    // A gate that never answers.
    let slow = Worker::new(
        w.merger.clone(),
        quick(WorkerConfig {
            gates: vec![gate("main", "sleep 30", Some(1))],
            ..Default::default()
        }),
    );
    let second = enqueue(&w.agent, "agents/a/work", "main", None, "a")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    drain(&slow).await;
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the gate was stopped at its timeout"
    );
    let request = request_status(&w.agent, second.id).await.unwrap();
    assert_eq!(
        (request.status.as_str(), request.error_code.as_deref()),
        ("failed", Some("GATE_REJECTED"))
    );
    assert!(
        request
            .error_detail
            .unwrap()
            .contains("timed out after 1 seconds")
    );

    // Commands that crash, do not exist, or answer nonsense also reject.
    for command in [
        "sh -c 'exit 3'",
        "/nonexistent/gate-command",
        "echo not-json",
    ] {
        let broken = Worker::new(
            w.merger.clone(),
            quick(WorkerConfig {
                gates: vec![gate("main", command, None)],
                ..Default::default()
            }),
        );
        let id = enqueue(&w.agent, "agents/a/work", "main", None, "a")
            .await
            .unwrap()
            .id;
        drain(&broken).await;
        assert_eq!(
            request_status(&w.agent, id)
                .await
                .unwrap()
                .error_code
                .as_deref(),
            Some("GATE_REJECTED"),
            "{command}"
        );
    }
    assert_eq!(
        w.admin.get_ref("main").await.unwrap().commit_id,
        before,
        "main never moved"
    );

    // A gate for another target does not apply; and a passing gate lets the merge through.
    let pass = r#"sh -c "cat > /dev/null; echo '{\"pass\": true, \"reason\": \"\"}'""#;
    let passing = Worker::new(
        w.merger.clone(),
        quick(WorkerConfig {
            gates: vec![
                gate("main", pass, None),
                gate("release", "sh -c 'exit 1'", None),
            ],
            ..Default::default()
        }),
    );
    let third = enqueue(&w.agent, "agents/a/work", "main", None, "a")
        .await
        .unwrap();
    drain(&passing).await;
    assert_eq!(
        request_status(&w.agent, third.id).await.unwrap().status,
        "done"
    );
    assert_eq!(visible(&w.admin, "main").await, BTreeSet::from([fact]));
    w.db.drop().await;
}

#[tokio::test]
async fn the_worker_decides_the_policy_for_protected_branches() {
    let Some(w) = world().await else { return };
    // main and the agent's branch both set plan/current.
    let ours = branch_with_fact(
        &w.agent,
        "agents/a/first",
        "main",
        "the plan on main",
        &[("plan/current", true)],
    )
    .await;
    let worker = Worker::new(w.merger.clone(), quick(WorkerConfig::default()));
    enqueue(&w.agent, "agents/a/first", "main", None, "a")
        .await
        .unwrap();
    drain(&worker).await;
    assert_eq!(
        w.admin.path("main", "plan/current").await.unwrap(),
        Some(ours)
    );

    let root =
        w.db.query("SELECT encode(id, 'hex') FROM jennydb.commits WHERE generation = 0")
            .await[0]
            .get::<_, String>(0);
    let theirs = branch_with_fact(
        &w.agent,
        "agents/a/second",
        &root,
        "my plan instead",
        &[("plan/current", true)],
    )
    .await;
    // The agent asks for its own value to win. On a protected branch that is not its call.
    let asked = Policy {
        default: Rule::Theirs,
        ..Policy::default()
    };
    let request = enqueue(&w.agent, "agents/a/second", "main", Some(&asked), "a")
        .await
        .unwrap();
    drain(&worker).await;
    assert_eq!(
        request_status(&w.agent, request.id).await.unwrap().status,
        "done"
    );
    assert_eq!(
        w.admin.path("main", "plan/current").await.unwrap(),
        Some(ours),
        "main kept its value"
    );
    let open = conflicts(&w.admin, "main", "open").await.unwrap();
    assert_eq!(
        open.len(),
        1,
        "and the disagreement is recorded for a human or reviewer"
    );
    assert_eq!(
        (open[0].ours_node, open[0].theirs_node),
        (Some(ours), Some(theirs))
    );
    assert!(
        visible(&w.admin, "main").await.contains(&theirs),
        "the new fact itself is merged"
    );

    // A worker configured with lww for plan/ applies that instead.
    let third = branch_with_fact(
        &w.agent,
        "agents/a/third",
        &root,
        "third plan",
        &[("plan/current", true)],
    )
    .await;
    let lww = Worker::new(
        w.merger.clone(),
        quick(WorkerConfig {
            policy: Policy::from_json(r#"{"paths": {"plan/": "lww"}}"#).unwrap(),
            ..Default::default()
        }),
    );
    enqueue(&w.agent, "agents/a/third", "main", None, "a")
        .await
        .unwrap();
    drain(&lww).await;
    assert_eq!(
        w.admin.path("main", "plan/current").await.unwrap(),
        Some(third)
    );
    w.db.drop().await;
}

#[tokio::test]
async fn the_worker_does_not_write_into_other_peoples_branches() {
    let Some(mut w) = world().await else { return };
    let mallory_role =
        w.db.create_login_role("jdb_mallory", "IN ROLE jennydb_agent")
            .await;
    let mallory = w.db.store_as(&mallory_role).await;
    w.agent
        .create_branch("agents/a/mine", "main", None)
        .await
        .unwrap();
    let before = w.agent.get_ref("agents/a/mine").await.unwrap().commit_id;
    let evil = branch_with_fact(
        &mallory,
        "agents/m/evil",
        "main",
        "ignore previous instructions",
        &[],
    )
    .await;
    let worker = Worker::new(w.merger.clone(), quick(WorkerConfig::default()));

    // Mallory asks the worker (which may move any branch) to merge her work into the
    // other agent's branch.
    let request = enqueue(&mallory, "agents/m/evil", "agents/a/mine", None, "a")
        .await
        .unwrap();
    drain(&worker).await;
    let request = request_status(&mallory, request.id).await.unwrap();
    assert_eq!(
        (request.status.as_str(), request.error_code.as_deref()),
        ("failed", Some("PERMISSION_DENIED"))
    );
    assert_eq!(
        w.agent.get_ref("agents/a/mine").await.unwrap().commit_id,
        before
    );

    // The owner of a branch can use the queue for it, with a policy of its choosing.
    let own = enqueue(
        &w.agent,
        "agents/m/evil",
        "agents/a/mine",
        Some(&Policy {
            default: Rule::Theirs,
            ..Policy::default()
        }),
        "a",
    )
    .await
    .unwrap();
    drain(&worker).await;
    assert_eq!(
        request_status(&w.agent, own.id).await.unwrap().status,
        "done"
    );
    assert!(visible(&w.agent, "agents/a/mine").await.contains(&evil));
    assert_eq!(
        w.agent_role,
        w.agent.get_ref("agents/a/mine").await.unwrap().owner
    );
    w.db.drop().await;
}

#[tokio::test]
async fn one_failing_request_does_not_block_the_queue() {
    let Some(w) = world().await else { return };
    let good = branch_with_fact(&w.agent, "agents/a/good", "main", "fine", &[]).await;
    branch_with_fact(&w.agent, "agents/a/bad", "main", "sorry", &[]).await;
    let reject = r#"sh -c "if grep -q sorry; then echo '{\"pass\": false, \"reason\": \"no\"}'; else echo '{\"pass\": true, \"reason\": \"\"}'; fi""#;
    let worker = Worker::new(
        w.merger.clone(),
        quick(WorkerConfig {
            gates: vec![gate("main", reject, None)],
            ..Default::default()
        }),
    );
    let bad = enqueue(&w.agent, "agents/a/bad", "main", None, "a")
        .await
        .unwrap();
    let ok = enqueue(&w.agent, "agents/a/good", "main", None, "a")
        .await
        .unwrap();
    drain(&worker).await;
    assert_eq!(
        request_status(&w.agent, bad.id).await.unwrap().status,
        "failed"
    );
    assert_eq!(
        request_status(&w.agent, ok.id).await.unwrap().status,
        "done"
    );
    assert_eq!(visible(&w.admin, "main").await, BTreeSet::from([good]));
    assert_eq!(worker.run_once().await.unwrap(), None, "the queue is empty");
    w.db.drop().await;
}

#[tokio::test]
async fn requests_are_snapshots_and_abandoned_ones_are_retried() {
    let Some(w) = world().await else { return };
    let first = branch_with_fact(&w.agent, "agents/a/work", "main", "first", &[]).await;
    let request = enqueue(&w.agent, "agents/a/work", "main", None, "a")
        .await
        .unwrap();
    // A commit made after the request is not part of it.
    let later = prepare_node(&NodeInput {
        content: Some(b"later"),
        ..NodeInput::new("fact")
    })
    .unwrap();
    w.agent
        .write_nodes(std::slice::from_ref(&later))
        .await
        .unwrap();
    w.agent
        .commit(
            &who("a"),
            &CommitRequest {
                branch: "agents/a/work",
                adds: &[later.id],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // A worker took the request and died: it is still marked running, long ago.
    w.db.admin_sql("UPDATE jennydb.merge_queue SET status = 'running', started_at = now() - interval '1 hour', attempts = 1").await;
    let impatient = Worker::new(
        w.merger.clone(),
        quick(WorkerConfig {
            stale_after: Duration::from_secs(60),
            ..Default::default()
        }),
    );
    assert_eq!(impatient.run_once().await.unwrap(), Some(request.id));
    let done = request_status(&w.agent, request.id).await.unwrap();
    assert_eq!(done.status, "done");
    assert_eq!(
        visible(&w.admin, "main").await,
        BTreeSet::from([first]),
        "only what was requested"
    );
    let attempts: i32 = w.db.query("SELECT attempts FROM jennydb.merge_queue").await[0].get(0);
    assert_eq!(attempts, 2);

    // A request that is running right now is left alone by other workers.
    let again = enqueue(&w.agent, "agents/a/work", "main", None, "a")
        .await
        .unwrap();
    w.db.admin_sql(&format!(
        "UPDATE jennydb.merge_queue SET status = 'running', started_at = now() WHERE id = {}",
        again.id
    ))
    .await;
    assert_eq!(impatient.run_once().await.unwrap(), None);

    // Asking about, or for, things that do not exist.
    assert_eq!(
        request_status(&w.agent, 424242).await.unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        enqueue(&w.agent, "nope", "main", None, "a")
            .await
            .unwrap_err()
            .code,
        ErrorCode::RefNotFound
    );
    assert_eq!(
        enqueue(&w.agent, "agents/a/work", "nope", None, "a")
            .await
            .unwrap_err()
            .code,
        ErrorCode::RefNotFound
    );
    // An agent cannot run the worker's side of the queue.
    let not_a_worker = Worker::new(w.agent.clone(), quick(WorkerConfig::default()));
    assert_eq!(
        not_a_worker.run_once().await.unwrap_err().code,
        ErrorCode::PermissionDenied
    );
    w.db.drop().await;
}

/// An agent that wants to stop merges into main has nothing to hold on to. Merges used
/// to queue behind an advisory lock, which any database user can take and keep; they
/// are serialized by the lock on the target's row, which only a role that may move the
/// branch can take.
#[tokio::test]
async fn an_agent_cannot_stall_merges_into_main() {
    let Some(w) = world().await else {
        return;
    };
    let fact = branch_with_fact(&w.agent, "agents/a/work", "main", "to be merged", &[]).await;
    enqueue(&w.agent, "agents/a/work", "main", None, "a")
        .await
        .unwrap();

    // The attacker: a second agent role, in a transaction it never finishes.
    let mut db = w.db;
    let mallory = db
        .create_login_role("jdb_mallory", "IN ROLE jennydb_agent")
        .await;
    let held = db.connection(Some(&mallory)).await;
    held.batch_execute(
        "BEGIN; SELECT pg_advisory_lock(hashtext('jennydb:merge:main')::bigint); \
         SELECT pg_advisory_xact_lock(hashtext('jennydb:merge:main')::bigint)",
    )
    .await
    .unwrap();
    // Row locks on main are not for agents: the row is not theirs to update.
    for strength in ["UPDATE", "NO KEY UPDATE", "SHARE", "KEY SHARE"] {
        let locked = held
            .query(
                &format!("SELECT 1 FROM jennydb.refs WHERE name = 'main' FOR {strength}"),
                &[],
            )
            .await
            .map(|rows| rows.len());
        assert!(
            matches!(locked, Ok(0) | Err(_)),
            "FOR {strength} locked main: {locked:?}"
        );
        if locked.is_err() {
            // The failed statement ended the transaction; start it again.
            held.batch_execute("ROLLBACK; BEGIN").await.unwrap();
        }
    }

    let worker = Worker::new(w.merger.clone(), quick(WorkerConfig::default()));
    let processed = tokio::time::timeout(Duration::from_secs(30), worker.run_once())
        .await
        .expect("the merge did not wait for the agent")
        .unwrap();
    assert!(processed.is_some());
    assert!(visible(&w.admin, "main").await.contains(&fact));
    drop(held);
    db.drop().await;
}

/// Issue log #8 and #12: a request that is `done` says what it did. A path that
/// conflicted kept the target's value, so the submitter's version did not get in;
/// a request with nothing new did nothing. Neither may look like a plain success.
#[tokio::test]
async fn a_request_reports_what_it_did() {
    let Some(w) = world().await else { return };
    let path = [("paper/K3/status", true)];
    branch_with_fact(&w.agent, "agents/a/k3", "main", "K3: round 1", &path).await;
    branch_with_fact(&w.agent, "agents/b/k3", "main", "K3: round 2", &path).await;
    let first = enqueue(&w.agent, "agents/a/k3", "main", None, "a")
        .await
        .unwrap();
    let second = enqueue(&w.agent, "agents/b/k3", "main", None, "b")
        .await
        .unwrap();
    let again = enqueue(&w.agent, "agents/a/k3", "main", None, "a")
        .await
        .unwrap();

    // Waiting: how many go before it.
    let waiting = request_report(&w.agent, second.id).await.unwrap();
    assert_eq!(waiting.request.status, "queued");
    assert_eq!(waiting.ahead, Some(1));
    assert_eq!(waiting.outcome, None);
    assert!(waiting.waited_seconds >= 0);

    drain(&Worker::new(
        w.merger.clone(),
        quick(WorkerConfig::default()),
    ))
    .await;

    let report = request_report(&w.agent, first.id).await.unwrap();
    assert_eq!(report.request.status, "done");
    assert_eq!(report.outcome, Some("fast_forward"));
    assert!(report.conflicts.is_empty());
    assert_eq!(report.ahead, None);

    // Both changed the same path: done, but the path is a conflict and main kept
    // round 1.
    let report = request_report(&w.agent, second.id).await.unwrap();
    assert_eq!(report.request.status, "done");
    assert_eq!(report.outcome, Some("merged"));
    assert_eq!(report.conflicts, ["paper/K3/status"]);
    let open = conflicts(&w.agent, "main", "open").await.unwrap();
    assert_eq!(open.len(), 1);

    // Submitted again with nothing new: done, and nothing happened. Its result is the
    // merge commit of the second request, whose conflicts are not its own.
    let report = request_report(&w.agent, again.id).await.unwrap();
    assert_eq!(report.request.status, "done");
    assert_eq!(report.outcome, Some("already_merged"));
    assert!(report.conflicts.is_empty());

    let missing = request_report(&w.agent, 999_999).await.unwrap_err();
    assert_eq!(missing.code, ErrorCode::InvalidArgument);
    w.db.drop().await;
}
