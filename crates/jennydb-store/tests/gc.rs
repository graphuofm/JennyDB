//! T12: garbage collection, on a real Postgres.

use std::collections::BTreeSet;
use std::time::Duration;

use jennydb_store::core::{ErrorCode, NodeInput, ObjectId, PreparedNode, prepare_node};
use jennydb_store::testing::TestDb;
use jennydb_store::{CommitRequest, Identity, InitOptions, NodeFilter, Store};

const LIMIT: u64 = 1 << 30;

async fn setup() -> Option<(TestDb, Store)> {
    let db = TestDb::create().await?;
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    Some((db, store))
}

fn who() -> Identity {
    Identity {
        agent: "agent".into(),
        model: None,
        session: None,
    }
}

fn text(kind: &str, content: &str, from: &[ObjectId]) -> PreparedNode {
    prepare_node(&NodeInput {
        content: Some(content.as_bytes()),
        content_type: Some("text/plain"),
        derived_from: from,
        ..NodeInput::new(kind)
    })
    .unwrap()
}

async fn add(store: &Store, branch: &str, nodes: &[PreparedNode], paths: &[(&str, ObjectId)]) {
    store.write_nodes(nodes).await.unwrap();
    let adds: Vec<ObjectId> = nodes.iter().map(|n| n.id).collect();
    let paths: Vec<(String, Option<ObjectId>)> = paths
        .iter()
        .map(|(p, n)| ((*p).to_owned(), Some(*n)))
        .collect();
    store
        .commit(
            &who(),
            &CommitRequest {
                branch,
                adds: &adds,
                paths: &paths,
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

/// Makes everything written so far look two days old.
async fn age(db: &TestDb) {
    db.admin_sql(
        "UPDATE jennydb.objects SET created_at = created_at - interval '2 days';
         UPDATE jennydb.nodes SET created_at = created_at - interval '2 days';
         UPDATE jennydb.commits SET inserted_at = inserted_at - interval '2 days';",
    )
    .await;
}

async fn counts(db: &TestDb) -> (i64, i64, i64, i64) {
    let row = &db
        .query(
            "SELECT (SELECT count(*) FROM jennydb.objects), (SELECT count(*) FROM jennydb.nodes),
                    (SELECT count(*) FROM jennydb.commits), (SELECT count(*) FROM jennydb.object_refs)",
        )
        .await[0];
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

/// Reads everything reachable from every ref: all visible nodes with their full
/// content, their derivation, each ref's history and paths. Returns what was read.
async fn read_everything(store: &Store) -> BTreeSet<(String, ObjectId, usize)> {
    let mut seen = BTreeSet::new();
    for r in store.list_refs(None, 500, None).await.unwrap().items {
        assert!(!store.log(&r.name, 1000).await.unwrap().is_empty());
        for node in store
            .nodes(&r.name, &NodeFilter::default(), 500, None)
            .await
            .unwrap()
            .items
        {
            let content = store
                .read_node_content(&node.id, LIMIT)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", r.name));
            for (source, _) in store.derivation(&node.id, 50).await.unwrap() {
                store.read_node(&source.id).await.unwrap();
                store.read_node_content(&source.id, LIMIT).await.unwrap();
            }
            seen.insert((r.name.clone(), node.id, content.map_or(0, |c| c.len())));
        }
    }
    seen
}

#[tokio::test]
async fn collects_what_is_unreachable_and_old_and_nothing_else() {
    let Some((db, store)) = setup().await else {
        return;
    };
    for branch in ["keep", "drop"] {
        store.create_branch(branch, "main", None).await.unwrap();
    }
    // On the kept branch: a derivation chain whose source is never added to any branch,
    // a path target, split JSON with a long string, and content larger than one chunk.
    let source = text("axiom", "only ever a derivation source", &[]);
    let derived = text("lemma", "derived from the axiom", &[source.id]);
    let json = format!(r#"{{"output": "{}"}}"#, "y".repeat(5000));
    let split = prepare_node(&NodeInput {
        content: Some(json.as_bytes()),
        content_type: Some("application/json"),
        ..NodeInput::new("tool_call")
    })
    .unwrap();
    let big = text("trace", &"0123456789abcdef".repeat(20_000), &[]);
    let shared = text("note", "on both branches", &[]);
    store
        .write_nodes(std::slice::from_ref(&source))
        .await
        .unwrap();
    add(
        &store,
        "keep",
        &[derived.clone(), split.clone(), big.clone(), shared.clone()],
        &[("plan/current", derived.id)],
    )
    .await;
    // On the branch that will be deleted: things nobody else has, and the shared note.
    let lost = text("note", "only on the dropped branch", &[]);
    let lost_big = text("trace", &"fedcba9876543210".repeat(20_000), &[]);
    add(
        &store,
        "drop",
        &[lost.clone(), lost_big.clone(), shared.clone()],
        &[],
    )
    .await;
    add(
        &store,
        "drop",
        &[text("note", "a second commit there", &[])],
        &[],
    )
    .await;

    store.delete_branch("drop").await.unwrap();
    age(&db).await;
    let readable_before = read_everything(&store).await;
    let before = counts(&db).await;

    // A dry run reports and removes nothing.
    let plan = store.gc(true, None).await.unwrap();
    assert!(plan.dry_run);
    assert_eq!(
        (plan.commits, plan.nodes),
        (2, 3),
        "the two commits and three nodes only the dropped branch had"
    );
    // (The large content is repetitive and compresses to almost nothing.)
    assert!(plan.objects > 5 && plan.bytes > 0, "{plan:?}");
    assert_eq!(counts(&db).await, before, "a dry run deletes nothing");

    // The real run removes exactly that.
    let done = store.gc(false, None).await.unwrap();
    assert_eq!(
        (done.commits, done.nodes, done.objects, done.bytes),
        (plan.commits, plan.nodes, plan.objects, plan.bytes)
    );
    let after = counts(&db).await;
    assert_eq!(after.0, before.0 - done.objects as i64);
    assert_eq!(after.1, before.1 - 3);
    assert_eq!(after.2, before.2 - 2);

    // Everything reachable is still fully readable, and identical.
    assert_eq!(read_everything(&store).await, readable_before);
    assert_eq!(
        store
            .read_node_content(&split.id, LIMIT)
            .await
            .unwrap()
            .unwrap(),
        json.replace(": ", ":").as_bytes()
    );
    assert_eq!(
        store
            .read_node_content(&source.id, LIMIT)
            .await
            .unwrap()
            .unwrap(),
        b"only ever a derivation source"
    );
    assert_eq!(
        store.path("keep", "plan/current").await.unwrap(),
        Some(derived.id)
    );
    // What only the dropped branch had is gone.
    for gone in [&lost, &lost_big] {
        assert_eq!(
            store.read_node(&gone.id).await.unwrap_err().code,
            ErrorCode::NodeNotFound
        );
    }
    // No row points at something that no longer exists.
    let dangling: i64 = db
        .query(
            "SELECT (SELECT count(*) FROM jennydb.object_refs r WHERE NOT EXISTS (SELECT 1 FROM jennydb.objects o WHERE o.id = r.dst))
                  + (SELECT count(*) FROM jennydb.commit_adds a WHERE NOT EXISTS (SELECT 1 FROM jennydb.nodes n WHERE n.id = a.node_id))
                  + (SELECT count(*) FROM jennydb.nodes n WHERE n.payload_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM jennydb.objects o WHERE o.id = n.payload_id))",
        )
        .await[0]
        .get(0);
    assert_eq!(dangling, 0);

    // Collecting again finds nothing; the installation is healthy.
    let again = store.gc(false, None).await.unwrap();
    assert_eq!((again.commits, again.nodes, again.objects), (0, 0, 0));
    assert!(store.doctor().await.unwrap().healthy());
    db.drop().await;
}

#[tokio::test]
async fn the_grace_period_protects_new_data_and_what_it_points_at() {
    let Some((db, store)) = setup().await else {
        return;
    };
    // Written, not committed to any branch.
    let pending = text("draft", "written a moment ago", &[]);
    store
        .write_nodes(std::slice::from_ref(&pending))
        .await
        .unwrap();
    let kept = store.gc(false, None).await.unwrap();
    assert_eq!(
        (kept.nodes, kept.objects),
        (0, 0),
        "inside the grace period nothing is collected"
    );
    assert!(store.read_node(&pending.id).await.is_ok());

    // An old, unreachable node and its chunk...
    let old = text("old", "the same bytes", &[]);
    store.write_nodes(std::slice::from_ref(&old)).await.unwrap();
    age(&db).await;
    // ...whose chunk a new node now uses (the writer found it stored and did not write
    // it again). The new node is not on a branch yet either.
    let fresh = text("fresh", "the same bytes", &[]);
    let report = store
        .write_nodes(std::slice::from_ref(&fresh))
        .await
        .unwrap();
    assert_eq!(
        report.new_objects, 1,
        "only the node object is new; the chunk was reused"
    );

    let done = store.gc(false, None).await.unwrap();
    // The old drafts go (both are two days old now), the reused chunk stays.
    assert_eq!(done.nodes, 2);
    assert_eq!(
        store.read_node(&old.id).await.unwrap_err().code,
        ErrorCode::NodeNotFound
    );
    assert_eq!(
        store
            .read_node_content(&fresh.id, LIMIT)
            .await
            .unwrap()
            .unwrap(),
        b"the same bytes"
    );

    // With no grace period at all, the uncommitted node is collected too.
    let none = store.gc(false, Some(Duration::ZERO)).await.unwrap();
    assert_eq!(none.nodes, 1);
    assert_eq!(
        store.read_node(&fresh.id).await.unwrap_err().code,
        ErrorCode::NodeNotFound
    );
    db.drop().await;
}

#[tokio::test]
async fn expiry_legal_holds_and_pending_merge_requests() {
    let Some((db, store)) = setup().await else {
        return;
    };
    for branch in ["expired", "held", "queued", "alive"] {
        store.create_branch(branch, "main", Some(7)).await.unwrap();
        add(
            &store,
            branch,
            &[text("note", &format!("on {branch}"), &[])],
            &[],
        )
        .await;
    }
    let queued_head = store.get_ref("queued").await.unwrap().commit_id;
    db.admin_sql(&format!(
        "UPDATE jennydb.refs SET expires_at = now() - interval '1 hour' WHERE name IN ('expired', 'held', 'queued');
         UPDATE jennydb.refs SET legal_hold = true WHERE name = 'held';
         UPDATE jennydb.refs SET expires_at = now() - interval '1 hour' WHERE name = 'main';
         INSERT INTO jennydb.merge_queue (source, source_commit, target, enqueued_by) VALUES ('queued', '\\x{queued_head}', 'main', 'a');"
    ))
    .await;
    age(&db).await;

    let plan = store.gc(true, None).await.unwrap();
    assert_eq!(plan.expired_branches, 2);
    assert_eq!(
        store.list_refs(None, 50, None).await.unwrap().items.len(),
        5,
        "a dry run deletes no branch"
    );

    let done = store.gc(false, None).await.unwrap();
    assert_eq!(
        done.expired_branches, 2,
        "'expired' and 'queued'; not the held one, not protected main"
    );
    let names: Vec<String> = store
        .list_refs(None, 50, None)
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(names, ["alive", "held", "main"]);
    // The expired branch's data is gone; the pending merge request keeps its source.
    assert_eq!((done.commits, done.nodes), (1, 1));
    assert!(store.get_commit(&queued_head).await.is_ok());
    assert_eq!(
        store
            .nodes(&queued_head.to_hex(), &NodeFilter::default(), 10, None)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        read_everything(&store).await.len(),
        2,
        "the held and the alive branch, intact"
    );

    // Branch deletions by the collector are audited like any other.
    let deleted: i64 = db
        .query("SELECT count(*) FROM jennydb.audit_log WHERE action = 'delete'")
        .await[0]
        .get(0);
    assert_eq!(deleted, 2);
    assert!(store.verify_audit_log().await.unwrap().intact());

    // Once the request is finished, its commit can go too.
    db.admin_sql("UPDATE jennydb.merge_queue SET status = 'failed'")
        .await;
    assert_eq!(store.gc(false, None).await.unwrap().commits, 1);
    db.drop().await;
}

#[tokio::test]
async fn only_admins_collect() {
    let Some((mut db, admin)) = setup().await else {
        return;
    };
    let agent = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let merger = db
        .create_login_role("jdb_merger", "IN ROLE jennydb_merger")
        .await;
    let gc_admin = db
        .create_login_role("jdb_admin", "IN ROLE jennydb_admin")
        .await;
    admin
        .write_nodes(&[text("draft", "garbage", &[])])
        .await
        .unwrap();
    age(&db).await;
    for role in [&agent, &merger] {
        let e = db.store_as(role).await.gc(false, None).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::PermissionDenied, "{role}");
    }
    assert_eq!(counts(&db).await.1, 1, "nothing was collected");
    let done = db.store_as(&gc_admin).await.gc(false, None).await.unwrap();
    assert_eq!((done.nodes, done.objects), (1, 2));
    db.drop().await;
}

#[tokio::test]
async fn random_histories_survive_collection() {
    // T12 acceptance: after collecting on a random history, everything reachable can
    // still be read.
    let Some((db, store)) = setup().await else {
        return;
    };
    let mut seed = 0xfeed_beef_1234_5678u64;
    let mut rand = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut branches: Vec<String> = vec!["main".into()];
    let mut pool: Vec<ObjectId> = Vec::new();
    for i in 0..60 {
        let name = format!("b{i}");
        // Branch from any earlier branch, so histories share prefixes.
        let from = branches[rand(branches.len())].clone();
        store.create_branch(&name, &from, None).await.unwrap();
        for c in 0..1 + rand(3) {
            let sources: Vec<ObjectId> = (0..rand(3).min(pool.len()))
                .map(|_| pool[rand(pool.len())])
                .collect();
            let content = match rand(4) {
                0 => "z".repeat(70_000 + rand(50_000)), // a blob
                _ => format!("fact {i}.{c} {}", rand(1000)),
            };
            let node = text("fact", &content, &sources);
            pool.push(node.id);
            add(&store, &name, &[node], &[]).await;
        }
        branches.push(name);
    }
    // Delete about half of the branches, in random order.
    let mut dropped = 0;
    for name in branches.clone().iter().skip(1) {
        if rand(2) == 0 {
            store.delete_branch(name).await.unwrap();
            dropped += 1;
        }
    }
    assert!(dropped > 10);
    age(&db).await;
    let before = read_everything(&store).await;
    let done = store.gc(false, None).await.unwrap();
    assert!(done.commits > 0 && done.objects > 0, "{done:?}");
    assert_eq!(
        read_everything(&store).await,
        before,
        "everything reachable reads the same after collection"
    );
    assert_eq!(store.gc(false, None).await.unwrap().objects, 0);
    db.drop().await;
}

#[tokio::test]
async fn writers_and_the_collector_do_not_corrupt_each_other() {
    // With no grace period, anything not yet on a branch may be collected at any moment.
    // Writers may then have to write again, but what ends up on a branch must be whole.
    let Some((db, store)) = setup().await else {
        return;
    };
    let mut writers = Vec::new();
    for w in 0..12 {
        let store = store.clone();
        writers.push(tokio::spawn(async move {
            let branch = format!("w{w}");
            store.create_branch(&branch, "main", None).await.unwrap();
            let mut committed = 0;
            for i in 0..15 {
                // Shared content between writers, so chunks are reused across them.
                let node = text("fact", &format!("shared content {}", i % 5), &[]);
                let own = text(
                    "fact",
                    &format!("writer {w} step {i} {}", "x".repeat(2000)),
                    &[],
                );
                loop {
                    store
                        .write_nodes(&[node.clone(), own.clone()])
                        .await
                        .unwrap();
                    let request = CommitRequest {
                        branch: &branch,
                        adds: &[node.id, own.id],
                        ..Default::default()
                    };
                    match store.commit(&who(), &request).await {
                        Ok(_) => break,
                        // Collected between the write and the commit: write it again.
                        Err(e) if e.code == ErrorCode::NodeNotFound => continue,
                        Err(e) => panic!("{e}"),
                    }
                }
                committed += 1;
            }
            committed
        }));
    }
    let collector = {
        let store = store.clone();
        tokio::spawn(async move {
            let mut runs = 0;
            for _ in 0..25 {
                store.gc(false, Some(Duration::ZERO)).await.unwrap();
                runs += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            runs
        })
    };
    for writer in writers {
        assert_eq!(writer.await.unwrap(), 15);
    }
    assert_eq!(collector.await.unwrap(), 25);
    store.gc(false, Some(Duration::ZERO)).await.unwrap();

    // Every branch has all its facts, and every one of them reads back whole.
    let everything = read_everything(&store).await;
    for w in 0..12 {
        let on_branch = everything
            .iter()
            .filter(|(name, _, _)| name == &format!("w{w}"))
            .count();
        assert_eq!(
            on_branch,
            5 + 15,
            "writer {w}: 5 shared facts and 15 of its own"
        );
    }
    assert!(store.doctor().await.unwrap().healthy());
    db.drop().await;
}
