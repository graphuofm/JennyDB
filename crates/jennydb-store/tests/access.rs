//! SPEC A.16: access rules and principals, enforced by the database for every client.

use jennydb_store::core::{ErrorCode, NodeInput, prepare_node};
use jennydb_store::testing::TestDb;
use jennydb_store::{CommitRequest, Identity, InitOptions};

fn who(agent: &str) -> Identity {
    Identity {
        agent: agent.to_owned(),
        model: None,
        session: None,
    }
}

#[tokio::test]
async fn rules_limit_who_creates_which_branches_and_merges_where() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let owner = db.store().await;
    owner.init(InitOptions::default()).await.unwrap();
    let team_a = db.create_login_role("jdb_team_a", "").await;
    let alice = db
        .create_login_role("jdb_alice", &format!("IN ROLE jennydb_agent, {team_a}"))
        .await;
    let bob = db
        .create_login_role("jdb_bob", "IN ROLE jennydb_agent")
        .await;
    let boss = db
        .create_login_role("jdb_boss", "IN ROLE jennydb_admin")
        .await;
    let (alice_s, bob_s, boss_s) = (
        db.store_as(&alice).await,
        db.store_as(&bob).await,
        db.store_as(&boss).await,
    );

    // No rule: nothing changes.
    alice_s
        .create_branch("anything", "main", None)
        .await
        .unwrap();
    assert_eq!(alice_s.my_access().await.unwrap(), Default::default());
    assert!(alice_s.allowed(&alice, "merge", "main").await.unwrap());

    // Only admins make rules.
    let e = bob_s
        .grant_access(&bob, "branch", "*", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    let team_rule = boss_s
        .grant_access(&team_a, "branch", "teams/a/*", Some("team A works here"))
        .await
        .unwrap();
    assert_eq!(team_rule.granted_by, boss);
    boss_s
        .grant_access("public", "branch", "runs/*", None)
        .await
        .unwrap();
    boss_s
        .grant_access(&team_a, "merge", "teams/a/main", None)
        .await
        .unwrap();
    // Mistakes are explained.
    let long = "x".repeat(1001);
    for e in [
        boss_s
            .grant_access(&team_a, "branch", "x", Some(&long))
            .await
            .unwrap_err(),
        boss_s
            .allowed("no_such_role_anywhere", "branch", "x")
            .await
            .unwrap_err(),
        boss_s
            .set_principal("", "Name", "person", None, None)
            .await
            .unwrap_err(),
        boss_s
            .set_principal(&long[..64], "Name", "person", None, None)
            .await
            .unwrap_err(),
        boss_s
            .set_principal(&alice, &long[..201], "person", None, None)
            .await
            .unwrap_err(),
        boss_s
            .set_principal(&alice, "Name", "person", Some(&long[..201]), None)
            .await
            .unwrap_err(),
    ] {
        assert_eq!(e.code, ErrorCode::InvalidArgument, "{e:?}");
    }
    for (role, action, pattern) in [
        ("no_such_role_anywhere", "branch", "x"),
        (team_a.as_str(), "delete", "x"),
        (team_a.as_str(), "branch", "teams/*/x"),
        (team_a.as_str(), "branch", ""),
    ] {
        let e = boss_s
            .grant_access(role, action, pattern, None)
            .await
            .unwrap_err();
        assert_eq!(
            e.code,
            ErrorCode::InvalidArgument,
            "{role} {action} {pattern}"
        );
    }

    // Branches: alice through her team, bob only where everyone may.
    alice_s
        .create_branch("teams/a/lemma", "main", None)
        .await
        .unwrap();
    alice_s
        .create_branch("runs/alice", "main", None)
        .await
        .unwrap();
    let e = alice_s
        .create_branch("teams/b/lemma", "main", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert!(
        e.message.contains("may not create branch teams/b/lemma"),
        "{}",
        e.message
    );
    assert!(e.hint.contains("runs/*, teams/a/*"), "{}", e.hint);
    let e = bob_s
        .create_branch("teams/a/mine", "main", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert!(e.hint.contains("Allowed for"), "{}", e.hint);
    bob_s.create_branch("runs/bob", "main", None).await.unwrap();
    // A prefix covers names below it, not the prefix itself.
    assert!(!alice_s.allowed(&alice, "branch", "teams/a").await.unwrap());
    // The owner and admins are not limited.
    owner
        .create_branch("teams/z/owner", "main", None)
        .await
        .unwrap();
    boss_s
        .create_branch("teams/z/boss", "main", None)
        .await
        .unwrap();

    // Merges, enforced on the queue itself.
    assert!(
        alice_s
            .allowed(&alice, "merge", "teams/a/main")
            .await
            .unwrap()
    );
    assert!(!alice_s.allowed(&alice, "merge", "main").await.unwrap());
    assert!(!bob_s.allowed(&bob, "merge", "teams/a/main").await.unwrap());
    let head = owner.get_ref("main").await.unwrap().commit_id;
    let queue = |store: jennydb_store::Store, target: &'static str| async move {
        let client = store.connection().await.unwrap();
        client
            .execute(
                "INSERT INTO jennydb.merge_queue (source, source_commit, target, enqueued_by) \
                 VALUES ('runs/x', $1::bytea, $2, 'test')",
                &[&head.as_bytes().as_slice(), &target],
            )
            .await
    };
    let refused = queue(bob_s.clone(), "main").await.unwrap_err();
    assert_eq!(refused.code().unwrap().code(), "42501");
    let refused = queue(alice_s.clone(), "main").await.unwrap_err();
    assert!(
        refused
            .as_db_error()
            .unwrap()
            .hint()
            .unwrap()
            .contains("teams/a/main")
    );

    // What each may do, for status.
    let mine = alice_s.my_access().await.unwrap();
    assert_eq!(
        mine.branch,
        Some(vec!["runs/*".to_owned(), "teams/a/*".to_owned()])
    );
    assert_eq!(mine.merge, Some(vec!["teams/a/main".to_owned()]));
    assert_eq!(bob_s.my_access().await.unwrap().merge, Some(vec![]));
    assert_eq!(boss_s.my_access().await.unwrap(), Default::default());

    // Revoking keeps the rule, marked; a revoked rule stays revoked.
    let revoked = boss_s.revoke_access(team_rule.id).await.unwrap();
    assert_eq!(revoked.revoked_by.as_deref(), Some(boss.as_str()));
    assert!(revoked.revoked_at_ms.is_some());
    assert_eq!(
        boss_s.revoke_access(team_rule.id).await.unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let e = alice_s
        .create_branch("teams/a/later", "main", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert_eq!(boss_s.access_rules(false).await.unwrap().len(), 2);
    assert_eq!(boss_s.access_rules(true).await.unwrap().len(), 3);
    db.execute_as_admin_batch_expect_err(&format!(
        "UPDATE jennydb.access_rules SET revoked_at = NULL WHERE id = {}",
        team_rule.id
    ))
    .await;
    let boss_client = boss_s.connection().await.unwrap();
    let e = boss_client
        .execute("DELETE FROM jennydb.access_rules", &[])
        .await
        .unwrap_err();
    assert_eq!(e.code().unwrap().code(), "42501", "rules are never deleted");
    drop(boss_client);
    // Agents cannot change rules either.
    let alice_client = alice_s.connection().await.unwrap();
    assert!(
        alice_client
            .execute("UPDATE jennydb.access_rules SET revoked_at = now()", &[])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn principals_say_who_wrote_what() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let owner = db.store().await;
    owner.init(InitOptions::default()).await.unwrap();
    let alice = db
        .create_login_role("jdb_alice", "IN ROLE jennydb_agent")
        .await;
    let boss = db
        .create_login_role("jdb_boss", "IN ROLE jennydb_admin")
        .await;
    let (alice_s, boss_s) = (db.store_as(&alice).await, db.store_as(&boss).await);

    // An agent cannot say who it is.
    let e = alice_s
        .set_principal(&alice, "Someone Important", "person", None, None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    let p = boss_s
        .set_principal(
            &alice,
            "Literature agent",
            "agent",
            Some("#agents"),
            Some(&boss),
        )
        .await
        .unwrap();
    assert_eq!(
        (p.kind.as_str(), p.updated_by.as_str()),
        ("agent", boss.as_str())
    );
    assert_eq!(
        boss_s
            .set_principal(&alice, "x", "robot", None, None)
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );

    alice_s.create_branch("work", "main", None).await.unwrap();
    let node = prepare_node(&NodeInput {
        content: Some(b"a finding"),
        content_type: Some("text/plain"),
        ..NodeInput::new("note")
    })
    .unwrap();
    alice_s
        .write_nodes(std::slice::from_ref(&node))
        .await
        .unwrap();
    alice_s
        .commit(
            &who("lit"),
            &CommitRequest {
                branch: "work",
                adds: &[node.id],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let by = alice_s.attestations(&[node.id]).await.unwrap();
    assert_eq!(by[0].db_user, alice);
    assert_eq!(
        by[0].principal,
        Some((
            "Literature agent".to_owned(),
            "agent".to_owned(),
            Some(boss.clone())
        ))
    );
    assert_eq!(owner.principals().await.unwrap().len(), 1);
    assert!(boss_s.remove_principal(&alice).await.unwrap());
    assert!(!boss_s.remove_principal(&alice).await.unwrap());
    assert_eq!(
        alice_s.attestations(&[node.id]).await.unwrap()[0].principal,
        None
    );

    // Before migration 5, attestations still read; the new calls say what to do.
    db.admin_sql(
        "DROP TABLE jennydb.principals, jennydb.access_rules CASCADE; \
         DROP FUNCTION jennydb.allowed_patterns(text, text), jennydb.allowed(text, text, text), \
           jennydb.pattern_covers(text, text) CASCADE; \
         DROP FUNCTION jennydb.access_guard(), jennydb.access_rules_guard(), \
           jennydb.stamp_updated_by() CASCADE; \
         DELETE FROM jennydb.schema_migrations WHERE version = 5",
    )
    .await;
    assert_eq!(owner.attestations(&[node.id]).await.unwrap().len(), 1);
    assert_eq!(owner.my_access().await.unwrap(), Default::default());
    let e = owner.principals().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::SchemaMismatch);
    assert!(e.hint.contains("jennydb init"));
    assert_eq!(
        owner.init(InitOptions::default()).await.unwrap().applied,
        vec![5]
    );
    assert!(owner.principals().await.unwrap().is_empty());
}
