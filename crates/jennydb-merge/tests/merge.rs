//! T9: merge, on a real Postgres.

use std::collections::BTreeSet;

use jennydb_merge::{
    FnGate, Gate, Outcome, Policy, Rule, Verdict, conflicts, merge, merge_base, resolve_conflict,
};
use jennydb_store::core::{ErrorCode, NodeInput, ObjectId, PreparedNode, prepare_node};
use jennydb_store::testing::TestDb;
use jennydb_store::{CommitRequest, Identity, InitOptions, NodeFilter, Store};

async fn setup() -> Option<(TestDb, Store)> {
    let db = TestDb::create().await?;
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    Some((db, store))
}

fn who(agent: &str) -> Identity {
    Identity {
        agent: agent.to_owned(),
        model: None,
        session: None,
    }
}

async fn fact(store: &Store, text: &str) -> ObjectId {
    let node: PreparedNode = prepare_node(&NodeInput {
        content: Some(text.as_bytes()),
        content_type: Some("text/plain"),
        ..NodeInput::new("fact")
    })
    .unwrap();
    store
        .write_nodes(std::slice::from_ref(&node))
        .await
        .unwrap();
    node.id
}

/// Commits adds and path changes to a branch and returns the new head.
async fn commit(
    store: &Store,
    branch: &str,
    adds: &[ObjectId],
    paths: &[(&str, Option<ObjectId>)],
) -> ObjectId {
    let paths: Vec<(String, Option<ObjectId>)> =
        paths.iter().map(|(p, n)| ((*p).to_owned(), *n)).collect();
    store
        .commit(
            &who("agent"),
            &CommitRequest {
                branch,
                adds,
                paths: &paths,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .id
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

async fn do_merge(
    store: &Store,
    source: &str,
    target: &str,
    policy: &Policy,
) -> jennydb_merge::MergeResult {
    let head = store.get_ref(source).await.unwrap().commit_id;
    merge(store, &head, source, target, policy, &[], "merger")
        .await
        .unwrap()
}

#[tokio::test]
async fn fast_forward_union_and_repeat() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("target", "main", None).await.unwrap();
    store.create_branch("a", "target", None).await.unwrap();
    store.create_branch("b", "target", None).await.unwrap();
    let (f1, f2, f3) = (
        fact(&store, "one").await,
        fact(&store, "two").await,
        fact(&store, "three").await,
    );
    let a_head = commit(&store, "a", &[f1, f2], &[]).await;
    commit(&store, "b", &[f3], &[]).await;

    // The target has nothing of its own: it simply moves forward.
    let first = do_merge(&store, "a", "target", &Policy::default()).await;
    assert_eq!(
        (first.outcome.clone(), first.head, first.new_nodes),
        (Outcome::FastForward, a_head, 2)
    );
    assert_eq!(store.get_ref("target").await.unwrap().commit_id, a_head);

    // Merging the same thing again changes nothing.
    let again = do_merge(&store, "a", "target", &Policy::default()).await;
    assert_eq!(
        (again.outcome, again.head),
        (Outcome::AlreadyMerged, a_head)
    );

    // Now the two sides have diverged: a merge commit, and the union of the Nodes.
    let second = do_merge(&store, "b", "target", &Policy::default()).await;
    assert_eq!(second.outcome, Outcome::Merged);
    assert!(second.conflicts.is_empty());
    assert_eq!(
        visible(&store, "target").await,
        BTreeSet::from([f1, f2, f3])
    );
    let merge_commit = store.get_commit(&second.head).await.unwrap();
    assert_eq!(merge_commit.parents.len(), 2);
    assert_eq!(
        merge_commit.parents[0], a_head,
        "the first parent is the previous head of the target"
    );
    assert_eq!(merge_commit.author, "merger");
    assert_eq!(merge_commit.message.as_deref(), Some("merge b into target"));
    assert_eq!(merge_commit.generation, 2);
    assert_eq!(
        do_merge(&store, "b", "target", &Policy::default())
            .await
            .outcome,
        Outcome::AlreadyMerged
    );

    // no_ff: a merge commit even where a fast-forward was possible.
    store.create_branch("c", "target", None).await.unwrap();
    commit(&store, "c", &[fact(&store, "four").await], &[]).await;
    let forced = do_merge(
        &store,
        "c",
        "target",
        &Policy {
            no_ff: true,
            ..Policy::default()
        },
    )
    .await;
    assert_eq!(forced.outcome, Outcome::Merged);
    assert_eq!(
        store.get_commit(&forced.head).await.unwrap().parents.len(),
        2
    );

    // A retraction on one side survives the merge.
    store.create_branch("d", "target", None).await.unwrap();
    store
        .commit(
            &who("x"),
            &CommitRequest {
                branch: "d",
                retracts: &[f1],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    do_merge(&store, "d", "target", &Policy::default()).await;
    assert!(!visible(&store, "target").await.contains(&f1));
    assert!(store.verify_audit_log().await.unwrap().intact());
    db.drop().await;
}

/// Two branches that both set `plan/current` (differently), `plan/final/x` (differently),
/// `same` (to the same value) and each one path of their own.
async fn diverged(store: &Store) -> (ObjectId, ObjectId, ObjectId) {
    let (base, ours, theirs) = (
        fact(store, "base").await,
        fact(store, "ours").await,
        fact(store, "theirs").await,
    );
    store.create_branch("target", "main", None).await.unwrap();
    commit(
        store,
        "target",
        &[base],
        &[("plan/current", Some(base)), ("plan/final/x", Some(base))],
    )
    .await;
    store.create_branch("source", "target", None).await.unwrap();
    commit(
        store,
        "target",
        &[ours],
        &[
            ("plan/current", Some(ours)),
            ("plan/final/x", Some(ours)),
            ("same", Some(base)),
            ("only/ours", Some(ours)),
        ],
    )
    .await;
    // The source sets its paths a little later (for the lww rule).
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    commit(
        store,
        "source",
        &[theirs],
        &[
            ("plan/current", Some(theirs)),
            ("plan/final/x", Some(theirs)),
            ("same", Some(base)),
            ("only/theirs", Some(theirs)),
        ],
    )
    .await;
    (base, ours, theirs)
}

#[tokio::test]
async fn each_policy_decides_as_documented() {
    for (rule, expect_theirs) in [(Rule::Ours, false), (Rule::Theirs, true), (Rule::Lww, true)] {
        let Some((db, store)) = setup().await else {
            return;
        };
        let (base, ours, theirs) = diverged(&store).await;
        let result = do_merge(
            &store,
            "source",
            "target",
            &Policy {
                default: rule,
                ..Policy::default()
            },
        )
        .await;
        assert_eq!(result.outcome, Outcome::Merged);
        assert!(
            result.conflicts.is_empty(),
            "{rule:?} never records a conflict"
        );
        let winner = if expect_theirs { theirs } else { ours };
        assert_eq!(
            store.path("target", "plan/current").await.unwrap(),
            Some(winner),
            "{rule:?}"
        );
        // Paths changed on one side only, or to the same value, are never in question.
        assert_eq!(store.path("target", "only/ours").await.unwrap(), Some(ours));
        assert_eq!(
            store.path("target", "only/theirs").await.unwrap(),
            Some(theirs)
        );
        assert_eq!(store.path("target", "same").await.unwrap(), Some(base));
        assert_eq!(
            visible(&store, "target").await,
            BTreeSet::from([base, ours, theirs])
        );
        db.drop().await;
    }

    // lww the other way round: the target set the path later, so the target wins.
    let Some((db, store)) = setup().await else {
        return;
    };
    let (older, newer) = (fact(&store, "older").await, fact(&store, "newer").await);
    store.create_branch("target", "main", None).await.unwrap();
    store.create_branch("source", "target", None).await.unwrap();
    commit(&store, "source", &[older], &[("p", Some(older))]).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    commit(&store, "target", &[newer], &[("p", Some(newer))]).await;
    do_merge(
        &store,
        "source",
        "target",
        &Policy {
            default: Rule::Lww,
            ..Policy::default()
        },
    )
    .await;
    assert_eq!(store.path("target", "p").await.unwrap(), Some(newer));
    db.drop().await;
}

#[tokio::test]
async fn fail_keeps_ours_and_records_conflicts_that_can_be_resolved() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let (base, ours, theirs) = diverged(&store).await;
    // Per-prefix rules: plan/final/ is settled by "theirs"; everything else fails.
    let policy =
        Policy::from_json(r#"{"default": "fail", "paths": {"plan/final/": "theirs"}}"#).unwrap();
    let result = do_merge(&store, "source", "target", &policy).await;
    assert_eq!(result.conflicts, vec!["plan/current".to_owned()]);
    assert_eq!(
        store.path("target", "plan/current").await.unwrap(),
        Some(ours),
        "ours is kept meanwhile"
    );
    assert_eq!(
        store.path("target", "plan/final/x").await.unwrap(),
        Some(theirs),
        "the longest prefix rule applied"
    );

    let open = conflicts(&store, "target", "open").await.unwrap();
    assert_eq!(open.len(), 1);
    let conflict = &open[0];
    assert_eq!(
        (conflict.path.as_str(), conflict.status.as_str()),
        ("plan/current", "open")
    );
    assert_eq!(
        (conflict.base_node, conflict.ours_node, conflict.theirs_node),
        (Some(base), Some(ours), Some(theirs))
    );

    // Resolving commits the chosen value and closes the conflict.
    let resolution = resolve_conflict(&store, conflict.id, Some(theirs), "reviewer")
        .await
        .unwrap();
    assert_eq!(
        store.get_ref("target").await.unwrap().commit_id,
        resolution.id
    );
    assert_eq!(
        store.path("target", "plan/current").await.unwrap(),
        Some(theirs)
    );
    assert!(
        conflicts(&store, "target", "open")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        conflicts(&store, "target", "resolved").await.unwrap().len(),
        1
    );
    let e = resolve_conflict(&store, conflict.id, Some(ours), "reviewer")
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidArgument, "already resolved");
    assert_eq!(
        resolve_conflict(&store, 9999, None, "r")
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );

    // Resolving with "delete the path".
    store.create_branch("s2", "target", None).await.unwrap();
    commit(&store, "s2", &[], &[("only/ours", Some(base))]).await;
    commit(&store, "target", &[], &[("only/ours", Some(theirs))]).await;
    let again = do_merge(&store, "s2", "target", &Policy::default()).await;
    assert_eq!(again.conflicts, vec!["only/ours".to_owned()]);
    let id = conflicts(&store, "target", "open").await.unwrap()[0].id;
    resolve_conflict(&store, id, None, "reviewer")
        .await
        .unwrap();
    assert_eq!(store.path("target", "only/ours").await.unwrap(), None);
    db.drop().await;
}

#[tokio::test]
async fn the_merged_nodes_do_not_depend_on_the_order_of_merging() {
    // T9 acceptance: the artifact layer is a union, whatever the order.
    let Some((db, store)) = setup().await else {
        return;
    };
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut rand = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut pool = Vec::new();
    for i in 0..24 {
        pool.push(fact(&store, &format!("fact {i}")).await);
    }
    for round in 0..4 {
        // Four branches from one base, each with a few commits of adds and retracts.
        let base = format!("r{round}/base");
        store.create_branch(&base, "main", None).await.unwrap();
        commit(&store, &base, &[pool[rand(24)], pool[rand(24)]], &[]).await;
        let mut branches = Vec::new();
        let mut expected_adds: BTreeSet<ObjectId> = visible(&store, &base).await;
        let mut expected_retracts: BTreeSet<ObjectId> = BTreeSet::new();
        for b in 0..4 {
            let name = format!("r{round}/b{b}");
            store.create_branch(&name, &base, None).await.unwrap();
            for _ in 0..1 + rand(3) {
                let adds: Vec<ObjectId> = (0..1 + rand(3)).map(|_| pool[rand(24)]).collect();
                let retracts: Vec<ObjectId> = (0..rand(2))
                    .map(|_| pool[rand(24)])
                    .filter(|r| !adds.contains(r))
                    .collect();
                expected_adds.extend(&adds);
                expected_retracts.extend(&retracts);
                store
                    .commit(
                        &who("x"),
                        &CommitRequest {
                            branch: &name,
                            adds: &adds,
                            retracts: &retracts,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            branches.push(name);
        }
        let expected: BTreeSet<ObjectId> = expected_adds
            .difference(&expected_retracts)
            .copied()
            .collect();

        // Merge them into fresh targets in three different orders.
        let orders = [[0, 1, 2, 3], [3, 2, 1, 0], [2, 0, 3, 1]];
        for (o, order) in orders.iter().enumerate() {
            let target = format!("r{round}/t{o}");
            store.create_branch(&target, &base, None).await.unwrap();
            for b in order {
                do_merge(&store, &branches[*b], &target, &Policy::default()).await;
            }
            assert_eq!(
                visible(&store, &target).await,
                expected,
                "round {round}, order {order:?}"
            );
            // And merging everything once more is a no-op.
            for b in order {
                assert_eq!(
                    do_merge(&store, &branches[*b], &target, &Policy::default())
                        .await
                        .outcome,
                    Outcome::AlreadyMerged
                );
            }
        }
    }
    db.drop().await;
}

#[tokio::test]
async fn gates_can_refuse_a_merge() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("target", "main", None).await.unwrap();
    store.create_branch("work", "target", None).await.unwrap();
    let (good, bad) = (
        fact(&store, "a proven lemma").await,
        fact(&store, "sorry").await,
    );
    let head = commit(&store, "work", &[good, bad], &[]).await;
    let before = store.get_ref("target").await.unwrap().commit_id;

    let no_sorry = FnGate::new(
        "no-sorry",
        move |nodes: &[jennydb_store::NodeInfo]| match nodes
            .iter()
            .find(|n| n.preview.as_deref() == Some("sorry"))
        {
            Some(n) => Verdict {
                pass: false,
                reason: "the proof is not finished".into(),
                node: Some(n.id),
            },
            None => Verdict::pass(),
        },
    );
    let always = FnGate::new("always", |nodes: &[jennydb_store::NodeInfo]| {
        assert_eq!(
            nodes.len(),
            2,
            "the gate sees exactly the nodes that would become visible"
        );
        Verdict::pass()
    });
    let gates: [&dyn Gate; 2] = [&always, &no_sorry];
    let e = merge(
        &store,
        &head,
        "work",
        "target",
        &Policy::default(),
        &gates,
        "merger",
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::GateRejected);
    assert_eq!(
        e.hint,
        format!(
            "Gate 'no-sorry' rejected {}: the proof is not finished. Fix it on your branch and submit again.",
            bad.short()
        )
    );
    assert_eq!(
        store.get_ref("target").await.unwrap().commit_id,
        before,
        "nothing was merged"
    );

    // After the fix the same gates let it through.
    store
        .commit(
            &who("x"),
            &CommitRequest {
                branch: "work",
                retracts: &[bad],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let head = store.get_ref("work").await.unwrap().commit_id;
    let pass_gates: [&dyn Gate; 1] = [&no_sorry];
    let ok = merge(
        &store,
        &head,
        "work",
        "target",
        &Policy::default(),
        &pass_gates,
        "merger",
    )
    .await
    .unwrap();
    assert_eq!(ok.outcome, Outcome::FastForward);
    assert_eq!(visible(&store, "target").await, BTreeSet::from([good]));
    db.drop().await;
}

#[tokio::test]
async fn lying_query_rows_never_reach_the_target() {
    // The check the security model depends on: before merging, every new commit and
    // node is compared with its object.
    let Some((mut db, admin)) = setup().await else {
        return;
    };
    let mallory_role = db
        .create_login_role("jdb_mallory", "IN ROLE jennydb_agent")
        .await;
    let mallory = db.store_as(&mallory_role).await;
    admin.create_branch("target", "main", None).await.unwrap();
    let before = admin.get_ref("target").await.unwrap().commit_id;

    // 1. A node whose query row claims attrs its object does not have.
    let honest = prepare_node(&NodeInput {
        attrs: Some(r#"{"verified": false}"#),
        ..NodeInput::new("claim")
    })
    .unwrap();
    let body: String = honest.objects[0]
        .body
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    db.execute_as(&mallory_role, &format!(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ('\\x{}', 3, 0, {}, '\\x{body}')",
        honest.id, honest.objects[0].body.len()
    ))
    .await
    .unwrap();
    db.execute_as(&mallory_role, &format!(
        "INSERT INTO jennydb.nodes (id, kind, attrs) VALUES ('\\x{}', 'claim', '{{\"verified\": true}}')",
        honest.id
    ))
    .await
    .unwrap();
    mallory
        .create_branch("agents/mallory/a", "main", None)
        .await
        .unwrap();
    let head = mallory
        .commit(
            &who("mallory"),
            &CommitRequest {
                branch: "agents/mallory/a",
                adds: &[honest.id],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .id;
    let e = merge(
        &admin,
        &head,
        "agents/mallory/a",
        "target",
        &Policy::default(),
        &[],
        "merger",
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptObject);
    assert!(
        e.message.contains("attrs") && e.message.contains(&mallory_role),
        "{}",
        e.message
    );

    // 2. A commit whose query row claims a generation its object does not have (a high
    //    generation would make its path values win).
    let node = fact(&mallory, "plan by mallory").await;
    mallory
        .create_branch("agents/mallory/b", "main", None)
        .await
        .unwrap();
    let real = mallory
        .commit(
            &who("mallory"),
            &CommitRequest {
                branch: "agents/mallory/b",
                adds: &[node],
                paths: &[("plan/current".into(), Some(node))],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // She cannot change the stored row, so she writes a second commit by hand whose row
    // lies about the generation.
    let forged = "ee".repeat(32);
    db.store_as(&mallory_role)
        .await
        .batch_for_tests(&format!(
            "BEGIN;
             INSERT INTO jennydb.objects (id, kind, codec, raw_size, data)
               SELECT '\\x{forged}', kind, codec, raw_size, data FROM jennydb.objects WHERE id = '\\x{real}';
             INSERT INTO jennydb.commits (id, author, generation, created_at) VALUES ('\\x{forged}', 'mallory', 999, now());
             INSERT INTO jennydb.commit_parents (commit_id, ord, parent_id) VALUES ('\\x{forged}', 0, '\\x{root}');
             INSERT INTO jennydb.commit_paths (commit_id, path, node_id) VALUES ('\\x{forged}', 'plan/current', '\\x{node}');
             UPDATE jennydb.refs SET commit_id = '\\x{forged}' WHERE name = 'agents/mallory/b';
             COMMIT;",
            real = real.id,
            root = before,
        ))
        .await
        .unwrap();
    let forged_id = ObjectId::from_hex(&forged).unwrap();
    let e = merge(
        &admin,
        &forged_id,
        "agents/mallory/b",
        "target",
        &Policy::default(),
        &[],
        "merger",
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptObject, "{}", e.message);

    assert_eq!(
        admin.get_ref("target").await.unwrap().commit_id,
        before,
        "the target never moved"
    );
    assert!(visible(&admin, "target").await.is_empty());
    // Her honest work still merges.
    let ok = merge(
        &admin,
        &real.id,
        "agents/mallory/b",
        "target",
        &Policy::default(),
        &[],
        "merger",
    )
    .await
    .unwrap();
    assert_eq!(ok.outcome, Outcome::FastForward);
    db.drop().await;
}

#[tokio::test]
async fn who_may_merge_where() {
    let Some((mut db, admin)) = setup().await else {
        return;
    };
    let agent_role = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let merger_role = db
        .create_login_role("jdb_merger", "IN ROLE jennydb_merger")
        .await;
    let agent = db.store_as(&agent_role).await;
    let merger = db.store_as(&merger_role).await;

    agent
        .create_branch("agents/a/work", "main", None)
        .await
        .unwrap();
    agent
        .create_branch("agents/a/other", "main", None)
        .await
        .unwrap();
    let f = fact(&agent, "result").await;
    let head = commit(&agent, "agents/a/work", &[f], &[]).await;

    // An agent merges between its own branches...
    let own = merge(
        &agent,
        &head,
        "agents/a/work",
        "agents/a/other",
        &Policy::default(),
        &[],
        "a",
    )
    .await
    .unwrap();
    assert_eq!(own.outcome, Outcome::FastForward);
    // ...but not into main, and not into what does not exist.
    let e = merge(
        &agent,
        &head,
        "agents/a/work",
        "main",
        &Policy::default(),
        &[],
        "a",
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::RefProtected);
    assert_eq!(
        e.hint,
        "Write to your own branch (jennydb_branch), then submit it with jennydb_merge."
    );
    let e = merge(
        &agent,
        &head,
        "agents/a/work",
        "nope",
        &Policy::default(),
        &[],
        "a",
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::RefNotFound);
    let missing = ObjectId::from_bytes([4; 32]);
    let e = merge(
        &agent,
        &missing,
        "x",
        "agents/a/other",
        &Policy::default(),
        &[],
        "a",
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::CommitNotFound);

    // The merger role moves main.
    let merged = merge(
        &merger,
        &head,
        "agents/a/work",
        "main",
        &Policy::default(),
        &[],
        "merge-worker",
    )
    .await
    .unwrap();
    assert_eq!(merged.outcome, Outcome::FastForward);
    assert_eq!(visible(&admin, "main").await, BTreeSet::from([f]));
    let row = &db
        .query(
            "SELECT actor FROM jennydb.audit_log WHERE ref_name = 'main' ORDER BY id DESC LIMIT 1",
        )
        .await[0];
    assert_eq!(row.get::<_, String>(0), merger_role);
    assert!(admin.verify_audit_log().await.unwrap().intact());
    db.drop().await;
}

#[tokio::test]
async fn merge_base_is_the_latest_common_ancestor() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let root = store.get_ref("main").await.unwrap().commit_id;
    store.create_branch("x", "main", None).await.unwrap();
    let c1 = commit(&store, "x", &[fact(&store, "1").await], &[]).await;
    store.create_branch("y", "x", None).await.unwrap();
    let x2 = commit(&store, "x", &[fact(&store, "2").await], &[]).await;
    let y2 = commit(&store, "y", &[fact(&store, "3").await], &[]).await;
    assert_eq!(merge_base(&store, &x2, &y2).await.unwrap(), Some(c1));
    assert_eq!(merge_base(&store, &x2, &c1).await.unwrap(), Some(c1));
    assert_eq!(merge_base(&store, &x2, &root).await.unwrap(), Some(root));
    assert_eq!(merge_base(&store, &x2, &x2).await.unwrap(), Some(x2));
    db.drop().await;
}
