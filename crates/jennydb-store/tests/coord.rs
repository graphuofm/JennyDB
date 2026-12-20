//! T11: leases and the key-value store, on a real Postgres.

use std::collections::HashSet;

use jennydb_store::core::ErrorCode;
use jennydb_store::testing::TestDb;
use jennydb_store::{InitOptions, Store};

async fn setup() -> Option<(TestDb, Store)> {
    let db = TestDb::create().await?;
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    Some((db, store))
}

#[tokio::test]
async fn only_one_of_many_concurrent_claims_wins() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let mut tasks = Vec::new();
    for i in 0..50 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            store
                .claim("subgoal/lemma-42", &format!("agent-{i}"), 600)
                .await
                .unwrap()
        }));
    }
    let mut winners = Vec::new();
    for task in tasks {
        winners.extend(task.await.unwrap());
    }
    assert_eq!(winners.len(), 1, "exactly one claim succeeds");
    let held = store.lease("subgoal/lemma-42").await.unwrap().unwrap();
    assert_eq!(held, winners[0]);
    db.drop().await;
}

#[tokio::test]
async fn claim_extend_release() {
    let Some((db, store)) = setup().await else {
        return;
    };

    let lease = store
        .claim("task", "alice", 600)
        .await
        .unwrap()
        .expect("free lease");
    assert_eq!(
        (lease.key.as_str(), lease.holder.as_str()),
        ("task", "alice")
    );
    assert!(
        lease.expires_at.ends_with('Z') && lease.expires_at.len() == 20,
        "{}",
        lease.expires_at
    );
    let now_ms: f64 = db
        .query("SELECT (extract(epoch FROM now()) * 1000)::float8")
        .await[0]
        .get(0);
    let remaining = lease.expires_at_ms as f64 - now_ms;
    assert!(
        (590_000.0..=600_000.0).contains(&remaining),
        "about 600 s left, got {remaining} ms"
    );

    // Someone else is refused and told who holds it and until when.
    assert_eq!(store.claim("task", "bob", 600).await.unwrap(), None);
    let e = store.claim_or_fail("task", "bob", 600).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::LeaseHeld);
    assert_eq!(
        e.hint,
        format!(
            "Held by alice until {}. Pick another task, or check back later.",
            lease.expires_at
        )
    );

    // The holder can claim again, which extends the lease.
    let extended = store.claim("task", "alice", 1200).await.unwrap().unwrap();
    assert!(extended.expires_at_ms > lease.expires_at_ms + 500_000);

    // Only the holder can release.
    assert!(!store.release("task", "bob").await.unwrap());
    assert!(store.lease("task").await.unwrap().is_some());
    assert!(store.release("task", "alice").await.unwrap());
    assert_eq!(store.lease("task").await.unwrap(), None);
    assert!(
        !store.release("task", "alice").await.unwrap(),
        "releasing twice does nothing"
    );
    assert_eq!(
        store
            .claim_or_fail("task", "bob", 600)
            .await
            .unwrap()
            .holder,
        "bob"
    );
    db.drop().await;
}

#[tokio::test]
async fn an_expired_lease_can_be_taken_by_someone_else() {
    let Some((db, store)) = setup().await else {
        return;
    };

    // A real expiry: one second.
    store.claim("short", "alice", 1).await.unwrap().unwrap();
    assert_eq!(store.claim("short", "bob", 600).await.unwrap(), None);
    tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
    assert_eq!(
        store.lease("short").await.unwrap(),
        None,
        "an expired lease is not held"
    );
    assert_eq!(
        store
            .claim("short", "bob", 600)
            .await
            .unwrap()
            .unwrap()
            .holder,
        "bob"
    );

    // And a backdated one, with many agents racing for it.
    store.claim("stale", "alice", 600).await.unwrap().unwrap();
    db.admin_sql(
        "UPDATE jennydb.leases SET expires_at = now() - interval '1 second' WHERE key = 'stale'",
    )
    .await;
    let mut tasks = Vec::new();
    for i in 0..20 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            store
                .claim("stale", &format!("agent-{i}"), 600)
                .await
                .unwrap()
        }));
    }
    let mut winners = Vec::new();
    for task in tasks {
        winners.extend(task.await.unwrap());
    }
    assert_eq!(winners.len(), 1);
    assert_ne!(winners[0].holder, "alice");
    db.drop().await;
}

#[tokio::test]
async fn invalid_lease_arguments() {
    let Some((db, store)) = setup().await else {
        return;
    };
    for (key, holder, ttl) in [
        ("", "a", 600),
        ("k", "", 600),
        ("k", "a", 0),
        ("k", "a", u32::MAX),
        ("a\nb", "a", 600),
    ] {
        let e = store.claim(key, holder, ttl).await.unwrap_err();
        assert_eq!(
            e.code,
            ErrorCode::InvalidArgument,
            "{key:?} {holder:?} {ttl}"
        );
        assert!(e.hint.starts_with("Field "), "{}", e.hint);
    }
    db.drop().await;
}

#[tokio::test]
async fn kv_conditional_writes() {
    let Some((db, store)) = setup().await else {
        return;
    };
    assert_eq!(store.kv_get("plan").await.unwrap(), None);

    // 0 means "must not exist".
    assert_eq!(
        store
            .kv_set("plan", r#"{"step": 1}"#, 0, "alice")
            .await
            .unwrap(),
        1
    );
    let e = store
        .kv_set("plan", r#"{"step": 99}"#, 0, "bob")
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::VersionMismatch);
    assert_eq!(
        e.hint,
        "Current version is 1. Read the value again, then retry."
    );

    let (value, version) = store.kv_get("plan").await.unwrap().unwrap();
    assert_eq!(version, 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&value).unwrap(),
        serde_json::json!({"step": 1})
    );

    // The right version succeeds and bumps it; a stale one reports the current version.
    assert_eq!(
        store
            .kv_set("plan", r#"{"step": 2}"#, 1, "bob")
            .await
            .unwrap(),
        2
    );
    let e = store
        .kv_set("plan", r#"{"step": 3}"#, 1, "alice")
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::VersionMismatch);
    assert_eq!(
        e.hint,
        "Current version is 2. Read the value again, then retry."
    );

    // Writing with a version to a key that does not exist reports version 0.
    let e = store.kv_set("missing", "1", 3, "alice").await.unwrap_err();
    assert_eq!(
        e.hint,
        "Current version is 0. Read the value again, then retry."
    );

    let who: String = db
        .query("SELECT updated_by FROM jennydb.kv WHERE key = 'plan'")
        .await[0]
        .get(0);
    assert_eq!(who, "bob");

    // Any JSON value is fine; bad input is the caller's error.
    for value in ["null", "42", "\"text\"", "[1, 2]", "{\"名\": \"值\"}"] {
        store
            .kv_set(&format!("v/{value}"), value, 0, "alice")
            .await
            .unwrap();
    }
    for (value, expected) in [("{not json", 0), ("1", -1)] {
        let e = store
            .kv_set("bad", value, expected, "alice")
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument, "{value}");
    }
    let big = format!("\"{}\"", "x".repeat(70_000));
    assert_eq!(
        store
            .kv_set("bad", &big, 0, "alice")
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    db.drop().await;
}

#[tokio::test]
async fn concurrent_kv_writers_never_lose_an_update() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.kv_set("counter", "0", 0, "setup").await.unwrap();

    // 16 writers each add 5 to a shared counter with read-modify-write and retry.
    let mut tasks = Vec::new();
    for i in 0..16 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let mut versions = Vec::new();
            for _ in 0..5 {
                loop {
                    let (value, version) = store.kv_get("counter").await.unwrap().unwrap();
                    let next = value.parse::<i64>().unwrap() + 1;
                    match store
                        .kv_set("counter", &next.to_string(), version, &format!("w{i}"))
                        .await
                    {
                        Ok(v) => {
                            versions.push(v);
                            break;
                        }
                        Err(e) => assert_eq!(e.code, ErrorCode::VersionMismatch),
                    }
                }
            }
            versions
        }));
    }
    let mut all_versions = HashSet::new();
    for task in tasks {
        for v in task.await.unwrap() {
            assert!(all_versions.insert(v), "version {v} was handed out twice");
        }
    }
    let (value, version) = store.kv_get("counter").await.unwrap().unwrap();
    assert_eq!(value, "80", "every increment counted");
    assert_eq!(version, 81);
    db.drop().await;
}

#[tokio::test]
async fn agents_can_coordinate_and_readers_cannot_write() {
    let Some((mut db, _)) = setup().await else {
        return;
    };
    let agent = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let reader = db
        .create_login_role("jdb_reader", "IN ROLE jennydb_reader")
        .await;

    let as_agent = db.store_as(&agent).await;
    assert!(as_agent.claim("task", "a17", 600).await.unwrap().is_some());
    assert_eq!(as_agent.kv_set("k", "1", 0, "a17").await.unwrap(), 1);
    assert!(as_agent.release("task", "a17").await.unwrap());

    let as_reader = db.store_as(&reader).await;
    assert_eq!(
        as_reader.kv_get("k").await.unwrap(),
        Some(("1".to_owned(), 1))
    );
    assert_eq!(
        as_reader.claim("task", "r", 600).await.unwrap_err().code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        as_reader.kv_set("k", "2", 1, "r").await.unwrap_err().code,
        ErrorCode::PermissionDenied
    );
    db.drop().await;
}

#[tokio::test]
async fn coordination_needs_an_initialized_database() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    assert_eq!(
        store.claim("k", "a", 60).await.unwrap_err().code,
        ErrorCode::NotInitialized
    );
    assert_eq!(
        store.kv_get("k").await.unwrap_err().code,
        ErrorCode::NotInitialized
    );
    db.drop().await;
}

/// Issue log #21: who holds what, without knowing the keys.
#[tokio::test]
async fn active_claims_are_listed() {
    let Some((db, store)) = setup().await else {
        return;
    };
    assert_eq!(store.leases(10).await.unwrap(), (Vec::new(), 0));
    for (key, holder) in [
        ("paper/K7", "dagj#1"),
        ("paper/A3", "dagj#2"),
        ("paper/S8", "b22"),
    ] {
        store.claim(key, holder, 600).await.unwrap().unwrap();
    }
    store.claim("gone", "x", 1).await.unwrap().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (listed, total) = store.leases(2).await.unwrap();
    assert_eq!(total, 3, "the expired one is not counted");
    let keys: Vec<&str> = listed.iter().map(|l| l.key.as_str()).collect();
    assert_eq!(keys, ["paper/A3", "paper/K7"]);
    assert_eq!(listed[0].holder, "dagj#2");
    db.drop().await;
}
