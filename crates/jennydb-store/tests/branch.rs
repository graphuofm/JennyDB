//! T7: branches and commits, on a real Postgres.

use std::collections::HashSet;

use jennydb_store::core::{ErrorCode, NodeInput, ObjectId, PreparedNode, prepare_node};
use jennydb_store::testing::TestDb;
use jennydb_store::{CommitRequest, Identity, InitOptions, Store};

fn who(agent: &str) -> Identity {
    Identity {
        agent: agent.to_owned(),
        model: Some("test-model".into()),
        session: Some("s1".into()),
    }
}

async fn setup() -> Option<(TestDb, Store)> {
    let db = TestDb::create().await?;
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    Some((db, store))
}

fn note(text: &str) -> PreparedNode {
    prepare_node(&NodeInput {
        content: Some(text.as_bytes()),
        content_type: Some("text/plain"),
        ..NodeInput::new("note")
    })
    .unwrap()
}

/// Writes one node per text and returns the ids.
async fn write(store: &Store, texts: &[String]) -> Vec<ObjectId> {
    let nodes: Vec<PreparedNode> = texts.iter().map(|t| note(t)).collect();
    store.write_nodes(&nodes).await.unwrap();
    nodes.iter().map(|n| n.id).collect()
}

/// Hex ids of the nodes visible on a ref: adds of all ancestors minus retracts.
async fn visible(db: &TestDb, name: &str) -> HashSet<String> {
    let rows = db
        .query(&format!(
            "WITH RECURSIVE a(id) AS (
               SELECT commit_id::bytea FROM jennydb.refs WHERE name = '{name}'
               UNION SELECT p.parent_id::bytea FROM jennydb.commit_parents p JOIN a ON p.commit_id = a.id)
             SELECT DISTINCT encode(x.node_id, 'hex') FROM jennydb.commit_adds x JOIN a ON x.commit_id = a.id
             WHERE NOT EXISTS (SELECT 1 FROM jennydb.commit_retracts r JOIN a a2 ON r.commit_id = a2.id
                               WHERE r.node_id = x.node_id)"
        ))
        .await;
    rows.iter().map(|r| r.get(0)).collect()
}

#[tokio::test]
async fn branch_lifecycle() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let main = store.get_ref("main").await.unwrap();
    assert!(main.protected);

    let (branch, created) = store
        .create_branch("agents/a17/lemma-42", "main", Some(7))
        .await
        .unwrap();
    assert!(created);
    assert_eq!(branch.commit_id, main.commit_id);
    assert_eq!((branch.kind.as_str(), branch.protected), ("branch", false));
    let ttl_ms = branch.expires_at_ms.unwrap() - branch.updated_at_ms;
    assert!(
        (ttl_ms - 7 * 86_400_000).abs() < 60_000,
        "expires in 7 days, got {ttl_ms} ms"
    );

    // Creating it again returns the existing branch.
    let (again, created) = store
        .create_branch("agents/a17/lemma-42", "main", Some(7))
        .await
        .unwrap();
    assert!(!created);
    assert_eq!(again, branch);
    // No expiry.
    let (forever, _) = store
        .create_branch("keep", "agents/a17/lemma-42", None)
        .await
        .unwrap();
    assert_eq!(forever.expires_at_ms, None);

    assert_eq!(
        store
            .create_branch("x", "no-such", None)
            .await
            .unwrap_err()
            .code,
        ErrorCode::RefNotFound
    );
    for bad in ["", "a b", "/x", "x/", "a//b"] {
        assert_eq!(
            store
                .create_branch(bad, "main", None)
                .await
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument,
            "{bad}"
        );
    }
    let e = store.get_ref("nope").await.unwrap_err();
    assert_eq!(e.code, ErrorCode::RefNotFound);
    assert_eq!(
        e.hint,
        "Create it with jennydb_branch, or list branches with jennydb_status."
    );

    store.delete_branch("keep").await.unwrap();
    assert_eq!(
        store.get_ref("keep").await.unwrap_err().code,
        ErrorCode::RefNotFound
    );
    assert_eq!(
        store.delete_branch("keep").await.unwrap_err().code,
        ErrorCode::RefNotFound
    );
    // Not even the owner of the tables deletes main through this interface.
    assert_eq!(
        store.delete_branch("main").await.unwrap_err().code,
        ErrorCode::RefProtected
    );
    assert!(store.get_ref("main").await.is_ok());
    db.drop().await;
}

#[tokio::test]
async fn listing_is_paged_and_prefixes_are_literal() {
    let Some((db, store)) = setup().await else {
        return;
    };
    for name in [
        "agents/a/1",
        "agents/a/2",
        "agents/b/1",
        "agents/a_x/1",
        "other",
    ] {
        store.create_branch(name, "main", None).await.unwrap();
    }
    let names = |page: &jennydb_store::Page<jennydb_store::RefInfo>| -> Vec<String> {
        page.items.iter().map(|r| r.name.clone()).collect()
    };
    let all = store.list_refs(None, 50, None).await.unwrap();
    assert_eq!(
        names(&all),
        [
            "agents/a/1",
            "agents/a/2",
            "agents/a_x/1",
            "agents/b/1",
            "main",
            "other"
        ]
    );
    assert_eq!(all.next_cursor, None);

    let first = store.list_refs(Some("agents/"), 2, None).await.unwrap();
    assert_eq!(names(&first), ["agents/a/1", "agents/a/2"]);
    let second = store
        .list_refs(Some("agents/"), 2, first.next_cursor.as_deref())
        .await
        .unwrap();
    assert_eq!(names(&second), ["agents/a_x/1", "agents/b/1"]);
    assert_eq!(second.next_cursor, None);

    // '_' and '%' are ordinary characters, not wildcards.
    assert_eq!(
        names(&store.list_refs(Some("agents/a_"), 50, None).await.unwrap()),
        ["agents/a_x/1"]
    );
    assert!(
        store
            .list_refs(Some("%"), 50, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    db.drop().await;
}

#[tokio::test]
async fn commit_records_everything() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let (branch, _) = store.create_branch("work", "main", None).await.unwrap();
    let ids = write(&store, &["one".into(), "two".into(), "three".into()]).await;

    let first = store
        .commit(
            &who("a17"),
            &CommitRequest {
                branch: "work",
                adds: &[ids[1], ids[0], ids[1]],
                paths: &[("plan/current".into(), Some(ids[0]))],
                message: Some("first"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(first.parents, vec![branch.commit_id]);
    assert_eq!(
        (
            first.generation,
            first.author.as_str(),
            first.message.as_deref()
        ),
        (1, "a17", Some("first"))
    );
    assert_eq!(store.get_ref("work").await.unwrap().commit_id, first.id);
    assert_eq!(
        store.get_commit(&first.id).await.unwrap(),
        first,
        "the stored object says the same"
    );

    let second = store
        .commit(
            &who("a17"),
            &CommitRequest {
                branch: "work",
                adds: &[ids[2]],
                retracts: &[ids[1]],
                paths: &[("plan/current".into(), None)],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (second.parents.clone(), second.generation),
        (vec![first.id], 2)
    );
    assert_eq!(
        visible(&db, "work").await,
        HashSet::from([ids[0].to_hex(), ids[2].to_hex()])
    );

    // Query rows and provenance.
    let row = &db
        .query(&format!(
            "SELECT author, generation, message, db_user = current_user,
                    (SELECT count(*) FROM jennydb.commit_adds a WHERE a.commit_id = c.id),
                    (SELECT count(*) FROM jennydb.commit_paths p WHERE p.commit_id = c.id),
                    abs(extract(epoch FROM created_at - now())) < 60
             FROM jennydb.commits c WHERE id = '\\x{}'",
            first.id
        ))
        .await[0];
    assert_eq!(
        (row.get::<_, String>(0), row.get::<_, i64>(1)),
        ("a17".to_owned(), 1)
    );
    assert_eq!(row.get::<_, Option<String>>(2).as_deref(), Some("first"));
    assert!(row.get::<_, bool>(3));
    assert_eq!((row.get::<_, i64>(4), row.get::<_, i64>(5)), (2, 1));
    assert!(row.get::<_, bool>(6), "created_at is now");
    let attested = db
        .query(&format!(
            "SELECT agent, model, session FROM jennydb.attestations WHERE commit_id = '\\x{}'",
            first.id
        ))
        .await;
    assert_eq!(attested.len(), 2);
    for row in &attested {
        assert_eq!(
            (
                row.get::<_, String>(0),
                row.get::<_, Option<String>>(1),
                row.get::<_, Option<String>>(2)
            ),
            (
                "a17".to_owned(),
                Some("test-model".to_owned()),
                Some("s1".to_owned())
            )
        );
    }
    let deleted: bool = db
        .query(&format!(
            "SELECT node_id IS NULL FROM jennydb.commit_paths WHERE commit_id = '\\x{}'",
            second.id
        ))
        .await[0]
        .get(0);
    assert!(deleted, "a path deletion is stored as NULL");

    // The audit chain covers every move of the branch.
    assert!(store.verify_audit_log().await.unwrap().broken.is_empty());
    db.drop().await;
}

#[tokio::test]
async fn commit_errors() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("work", "main", None).await.unwrap();
    let ids = write(&store, &["x".into()]).await;
    let req = |branch: &'static str| CommitRequest {
        branch,
        ..Default::default()
    };

    let e = store
        .commit(
            &who("a"),
            &CommitRequest {
                adds: &ids,
                ..req("main")
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RefProtected);
    assert_eq!(e.message, "Branch 'main' is protected.");
    assert_eq!(
        e.hint,
        "Write to your own branch (jennydb_branch), then submit it with jennydb_merge."
    );

    assert_eq!(
        store
            .commit(
                &who("a"),
                &CommitRequest {
                    adds: &ids,
                    ..req("nope")
                }
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::RefNotFound
    );

    let unknown = ObjectId::from_bytes([9; 32]);
    for request in [
        CommitRequest {
            adds: &[unknown],
            ..req("work")
        },
        CommitRequest {
            retracts: &[unknown],
            ..req("work")
        },
        CommitRequest {
            paths: &[("p".into(), Some(unknown))],
            ..req("work")
        },
    ] {
        let e = store.commit(&who("a"), &request).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::NodeNotFound);
        assert_eq!(e.hint, "Check the id with jennydb_query.");
    }
    let e = store
        .commit(
            &who("a"),
            &CommitRequest {
                paths: &[("/bad".into(), None)],
                ..req("work")
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidPath);
    assert_eq!(
        store
            .commit(
                &who(""),
                &CommitRequest {
                    adds: &ids,
                    ..req("work")
                }
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );

    // A tag cannot be committed to.
    db.admin_sql("INSERT INTO jennydb.refs (name, commit_id, kind) SELECT 'v1', commit_id, 'tag' FROM jennydb.refs WHERE name = 'main'").await;
    assert_eq!(
        store
            .commit(
                &who("a"),
                &CommitRequest {
                    adds: &ids,
                    ..req("v1")
                }
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );

    // None of the failures left a commit behind.
    let commits: i64 = db.query("SELECT count(*) FROM jennydb.commits").await[0].get(0);
    assert_eq!(commits, 1, "only the root commit");
    assert_eq!(
        store.get_commit(&unknown).await.unwrap_err().code,
        ErrorCode::CommitNotFound
    );
    db.drop().await;
}

#[tokio::test]
async fn the_same_idempotency_key_returns_the_same_commit() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("work", "main", None).await.unwrap();
    let ids = write(&store, &["x".into(), "y".into()]).await;
    let request = CommitRequest {
        branch: "work",
        adds: &ids[..1],
        idempotency_key: Some("attempt-1"),
        ..Default::default()
    };

    let first = store.commit(&who("a17"), &request).await.unwrap();
    // The same request again returns the first commit and writes nothing.
    let retry = store.commit(&who("a17"), &request).await.unwrap();
    assert_eq!(retry, first);
    assert_eq!(store.get_ref("work").await.unwrap().commit_id, first.id);

    // The key with anything else is a mistake, not a retry: answering it with the first
    // commit would report as saved what was never committed.
    store
        .create_branch("elsewhere", "main", None)
        .await
        .unwrap();
    let paths = [("p".to_owned(), Some(ids[0]))];
    for different in [
        CommitRequest {
            adds: &ids,
            ..request.clone()
        },
        CommitRequest {
            retracts: &ids[1..],
            ..request.clone()
        },
        CommitRequest {
            paths: &paths,
            ..request.clone()
        },
        CommitRequest {
            message: Some("another message"),
            ..request.clone()
        },
        CommitRequest {
            branch: "elsewhere",
            ..request.clone()
        },
    ] {
        let error = store.commit(&who("a17"), &different).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert!(error.hint.contains("idempotency_key"), "{}", error.hint);
    }
    assert_eq!(store.get_ref("work").await.unwrap().commit_id, first.id);
    assert_eq!(
        store.get_ref("elsewhere").await.unwrap().commit_id,
        first.parents[0],
        "nothing was committed elsewhere"
    );

    // The key is per author.
    let other = store.commit(&who("b3"), &request).await.unwrap();
    assert_ne!(other.id, first.id);

    // Twenty concurrent commits with one key: one commit.
    store.create_branch("race", "main", None).await.unwrap();
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let (store, ids) = (store.clone(), ids.clone());
        tasks.push(tokio::spawn(async move {
            let request = CommitRequest {
                branch: "race",
                adds: &ids,
                idempotency_key: Some("same-key"),
                ..Default::default()
            };
            store.commit(&who("racer"), &request).await.unwrap().id
        }));
    }
    let mut seen = HashSet::new();
    for task in tasks {
        seen.insert(task.await.unwrap());
    }
    assert_eq!(seen.len(), 1, "every caller got the same commit");
    let n: i64 = db
        .query("SELECT count(*) FROM jennydb.commits WHERE author = 'racer'")
        .await[0]
        .get(0);
    assert_eq!(n, 1);
    db.drop().await;
}

#[tokio::test]
async fn fifty_concurrent_writers_on_one_branch_lose_nothing() {
    // T7 acceptance, second half.
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("shared", "main", None).await.unwrap();
    let mut tasks = Vec::new();
    for i in 0..50 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let ids = write(&store, &[format!("fact from writer {i}")]).await;
            let request = CommitRequest {
                branch: "shared",
                adds: &ids,
                ..Default::default()
            };
            let commit = store
                .commit(&who(&format!("w{i}")), &request)
                .await
                .unwrap();
            (ids[0], commit.id)
        }));
    }
    let mut nodes = HashSet::new();
    let mut commits = HashSet::new();
    for task in tasks {
        let (node, commit) = task.await.unwrap();
        nodes.insert(node.to_hex());
        commits.insert(commit);
    }
    assert_eq!(commits.len(), 50, "fifty distinct commits");
    assert_eq!(visible(&db, "shared").await, nodes, "every fact is visible");
    let head = store
        .get_commit(&store.get_ref("shared").await.unwrap().commit_id)
        .await
        .unwrap();
    assert_eq!(head.generation, 50, "a single chain of fifty commits");
    db.drop().await;
}

#[tokio::test]
async fn a_thousand_writers_each_on_their_own_branch() {
    // T7 acceptance, first half.
    let Some((db, store)) = setup().await else {
        return;
    };
    let mut tasks = Vec::new();
    for i in 0..1000 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let branch = format!("agents/w{i}/task");
            store.create_branch(&branch, "main", Some(7)).await.unwrap();
            let ids = write(&store, &[format!("result {i}")]).await;
            let commit = store
                .commit(
                    &who(&format!("w{i}")),
                    &CommitRequest {
                        branch: &branch,
                        adds: &ids,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            (branch, ids[0], commit.id)
        }));
    }
    let mut results = Vec::new();
    for task in tasks {
        results.push(task.await.unwrap());
    }
    let rows = db
        .query(
            "SELECT r.name, encode(r.commit_id, 'hex'), encode(a.node_id, 'hex')
             FROM jennydb.refs r JOIN jennydb.commit_adds a ON a.commit_id = r.commit_id WHERE r.name <> 'main'",
        )
        .await;
    let stored: HashSet<(String, String, String)> = rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    let expected: HashSet<(String, String, String)> = results
        .iter()
        .map(|(b, n, c)| (b.clone(), c.to_hex(), n.to_hex()))
        .collect();
    assert_eq!(stored.len(), 1000);
    assert_eq!(
        stored, expected,
        "every branch points at its own commit with its own fact"
    );
    db.drop().await;
}

#[tokio::test]
async fn path_conflicts_are_reported_against_the_head_the_caller_saw() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let (branch, _) = store.create_branch("plan", "main", None).await.unwrap();
    let ids = write(&store, &["a".into(), "b".into(), "c".into()]).await;
    let seen = branch.commit_id; // both writers looked at the branch here

    let path = |p: &str, id: ObjectId| vec![(p.to_owned(), Some(id))];
    let alice = path("plan/current", ids[0]);
    store
        .commit(
            &who("alice"),
            &CommitRequest {
                branch: "plan",
                paths: &alice,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Bob decided on the old head and changes the same path: a conflict.
    let bob = path("plan/current", ids[1]);
    let e = store
        .commit(
            &who("bob"),
            &CommitRequest {
                branch: "plan",
                paths: &bob,
                expected_head: Some(seen),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RefConflict);
    assert_eq!(
        e.hint,
        "Path plan/current changed on plan. Read it again with jennydb_read, then retry your write."
    );

    // A different path, or only new facts, go on top of the new head.
    let other = path("notes/summary", ids[1]);
    store
        .commit(
            &who("bob"),
            &CommitRequest {
                branch: "plan",
                paths: &other,
                expected_head: Some(seen),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .commit(
            &who("bob"),
            &CommitRequest {
                branch: "plan",
                adds: &ids[2..],
                expected_head: Some(seen),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // After reading the branch again, Bob may change the path.
    let head = store.get_ref("plan").await.unwrap().commit_id;
    store
        .commit(
            &who("bob"),
            &CommitRequest {
                branch: "plan",
                paths: &bob,
                expected_head: Some(head),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Without expected_head nothing is checked: last writer wins.
    store
        .commit(
            &who("carol"),
            &CommitRequest {
                branch: "plan",
                paths: &alice,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    db.drop().await;
}

#[tokio::test]
async fn oversized_commits_are_split_into_a_chain() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let (branch, _) = store.create_branch("bulk", "main", None).await.unwrap();
    let ids = write(
        &store,
        &(0..25).map(|i| format!("n{i}")).collect::<Vec<_>>(),
    )
    .await;
    let paths = vec![("plan/current".to_owned(), Some(ids[0]))];

    // 20 adds + 5 retracts with at most 10 changes per commit: three commits.
    let request = CommitRequest {
        branch: "bulk",
        adds: &ids[..20],
        retracts: &ids[20..],
        paths: &paths,
        message: Some("bulk import"),
        idempotency_key: Some("bulk-1"),
        ..Default::default()
    };
    let head = store
        .commit_with_limit(&who("importer"), &request, 10)
        .await
        .unwrap();
    assert_eq!(head.generation, 3);
    let sizes = db
        .query(
            "SELECT (SELECT count(*) FROM jennydb.commit_adds a WHERE a.commit_id = c.id)
                  + (SELECT count(*) FROM jennydb.commit_retracts r WHERE r.commit_id = c.id),
                    (SELECT count(*) FROM jennydb.commit_paths p WHERE p.commit_id = c.id),
                    idempotency_key
             FROM jennydb.commits c WHERE generation > 0 ORDER BY generation",
        )
        .await;
    let shape: Vec<(i64, i64, Option<String>)> = sizes
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(
        shape,
        vec![
            (10, 0, None),
            (10, 0, None),
            (5, 1, Some("bulk-1".to_owned()))
        ]
    );
    assert_eq!(visible(&db, "bulk").await.len(), 20);
    // A retry returns the last commit of the chain and adds nothing.
    assert_eq!(
        store
            .commit_with_limit(&who("importer"), &request, 10)
            .await
            .unwrap()
            .id,
        head.id
    );
    assert_eq!(store.get_ref("bulk").await.unwrap().commit_id, head.id);
    let _ = branch;
    db.drop().await;
}

#[tokio::test]
async fn agents_write_only_their_own_branches() {
    // T7 acceptance: an agent role writing someone else's branch is refused.
    let Some((mut db, admin)) = setup().await else {
        return;
    };
    let alice_role = db
        .create_login_role("jdb_alice", "IN ROLE jennydb_agent")
        .await;
    let mallory_role = db
        .create_login_role("jdb_mallory", "IN ROLE jennydb_agent")
        .await;
    let reader_role = db
        .create_login_role("jdb_reader", "IN ROLE jennydb_reader")
        .await;
    let alice = db.store_as(&alice_role).await;
    let mallory = db.store_as(&mallory_role).await;

    let (branch, _) = alice
        .create_branch("agents/alice/t", "main", Some(7))
        .await
        .unwrap();
    assert_eq!(branch.owner, alice_role);
    let ids = write(&alice, &["alice's fact".into()]).await;
    let mine = CommitRequest {
        branch: "agents/alice/t",
        adds: &ids,
        ..Default::default()
    };
    let head = alice.commit(&who("alice"), &mine).await.unwrap();

    // Mallory: cannot commit to it, delete it, or take the name.
    let theirs = write(&mallory, &["mallory's fact".into()]).await;
    let attack = CommitRequest {
        branch: "agents/alice/t",
        adds: &theirs,
        ..Default::default()
    };
    let e = mallory.commit(&who("alice"), &attack).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert_eq!(
        e.hint,
        "You can only write branches you own. Use jennydb_branch to get yours."
    );
    assert_eq!(
        mallory
            .delete_branch("agents/alice/t")
            .await
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    let e = mallory
        .create_branch("agents/alice/t", "main", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RefExists);
    assert_eq!(
        alice.get_ref("agents/alice/t").await.unwrap().commit_id,
        head.id,
        "untouched"
    );

    // Nobody commits to main directly: not an agent, not the owner.
    for store in [&alice, &mallory, &admin] {
        let e = store
            .commit(
                &who("x"),
                &CommitRequest {
                    branch: "main",
                    adds: &ids,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::RefProtected);
    }
    assert_eq!(
        mallory.delete_branch("main").await.unwrap_err().code,
        ErrorCode::RefProtected
    );

    // A reader can look but not write.
    let reader = db.store_as(&reader_role).await;
    assert_eq!(
        reader.get_ref("agents/alice/t").await.unwrap().commit_id,
        head.id
    );
    assert_eq!(
        reader
            .create_branch("r", "main", None)
            .await
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    let e = reader.commit(&who("r"), &mine).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);

    // Mallory's own branch works, and the commit is stamped with her database role
    // whatever agent name she claims.
    mallory
        .create_branch("agents/mallory/t", "main", None)
        .await
        .unwrap();
    let forged = mallory
        .commit(
            &who("alice"),
            &CommitRequest {
                branch: "agents/mallory/t",
                adds: &theirs,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let row = &db
        .query(&format!(
            "SELECT author, db_user FROM jennydb.commits WHERE id = '\\x{}'",
            forged.id
        ))
        .await[0];
    assert_eq!(row.get::<_, String>(0), "alice", "the name she claimed");
    assert_eq!(
        row.get::<_, String>(1),
        mallory_role,
        "the role that did it"
    );
    alice.delete_branch("agents/alice/t").await.unwrap();
    db.drop().await;
}
