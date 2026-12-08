//! Permission hardening: what an ordinary agent role must not be able to do, tried
//! against a real Postgres. Each case is an attack found in the security review.

use jennydb_store::core::ErrorCode;
use jennydb_store::error::from_pg;
use jennydb_store::testing::TestDb;
use jennydb_store::{InitOptions, Store};

const ROOT: &str = "'\\xa90fb768fac0ec2a1ecf21f9a67a0504678655f69af48d6d8255afc8aec24732'";

fn id(byte: u8) -> String {
    format!("'\\x{}'", format!("{byte:02x}").repeat(32))
}

struct World {
    db: TestDb,
    admin: Store,
    alice: String,
    mallory: String,
}

async fn world() -> Option<World> {
    let mut db = TestDb::create().await?;
    let admin = db.store().await;
    admin.init(InitOptions::default()).await.unwrap();
    let alice = db
        .create_login_role("jdb_alice", "IN ROLE jennydb_agent")
        .await;
    let mallory = db
        .create_login_role("jdb_mallory", "IN ROLE jennydb_agent")
        .await;
    Some(World {
        db,
        admin,
        alice,
        mallory,
    })
}

/// Runs statements as `role` in one transaction (simple query protocol).
async fn batch_as(db: &TestDb, role: &str, sql: &str) -> Result<(), tokio_postgres::Error> {
    let store = db.store_as(role).await;
    store.batch_for_tests(sql).await
}

async fn denied(db: &TestDb, role: &str, sql: &str) {
    let e = batch_as(db, role, sql).await.expect_err(sql);
    assert_eq!(
        from_pg(&e).code,
        ErrorCode::PermissionDenied,
        "{sql}\n-> {e}"
    );
}

/// SQL that writes a complete, new commit `c` (object, projection, one add, one path).
fn new_commit(c: u8, node: u8) -> String {
    let (c, n) = (id(c), id(node));
    format!(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({c}, 4, 0, 1, '\\x00');
         INSERT INTO jennydb.commits (id, author, generation, created_at) VALUES ({c}, 'a', 1, now());
         INSERT INTO jennydb.commit_parents (commit_id, ord, parent_id) VALUES ({c}, 0, {ROOT});
         INSERT INTO jennydb.commit_adds (commit_id, node_id) VALUES ({c}, {n});
         INSERT INTO jennydb.commit_paths (commit_id, path, node_id) VALUES ({c}, 'plan/current', {n});
         INSERT INTO jennydb.attestations (node_id, commit_id, agent) VALUES ({n}, {c}, 'a');"
    )
}

#[tokio::test]
async fn an_existing_commit_cannot_be_extended() {
    let Some(w) = world().await else { return };
    let n = id(0x66);

    // main points at the root commit. Nobody may add rows to it afterwards: not an agent...
    for sql in [
        format!("INSERT INTO jennydb.commit_adds (commit_id, node_id) VALUES ({ROOT}, {n})"),
        format!("INSERT INTO jennydb.commit_retracts (commit_id, node_id) VALUES ({ROOT}, {n})"),
        format!(
            "INSERT INTO jennydb.commit_paths (commit_id, path, node_id) VALUES ({ROOT}, 'plan/current', {n})"
        ),
        format!(
            "INSERT INTO jennydb.commit_parents (commit_id, ord, parent_id) VALUES ({ROOT}, 0, {ROOT})"
        ),
        format!(
            "INSERT INTO jennydb.attestations (node_id, commit_id, agent) VALUES ({n}, {ROOT}, 'alice')"
        ),
    ] {
        denied(&w.db, &w.mallory, &sql).await;
        // ...and not even the owner of the tables, by accident.
        let e = w.db.execute_as_admin_expect_err(&sql).await;
        assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied, "{sql}");
    }
    let visible: i64 = w.db.query("SELECT count(*) FROM jennydb.commit_adds").await[0].get(0);
    assert_eq!(visible, 0);

    // Writing a new commit with all its rows in one transaction works.
    batch_as(
        &w.db,
        &w.alice,
        &format!("BEGIN; {} COMMIT;", new_commit(0x10, 0x20)),
    )
    .await
    .unwrap();
    let adds: i64 = w.db.query("SELECT count(*) FROM jennydb.commit_adds").await[0].get(0);
    assert_eq!(adds, 1);

    // Once that transaction is over, the commit is closed: for others and for its author.
    let late = format!(
        "INSERT INTO jennydb.commit_adds (commit_id, node_id) VALUES ({}, {})",
        id(0x10),
        id(0x21)
    );
    denied(&w.db, &w.mallory, &late).await;
    denied(&w.db, &w.alice, &late).await;

    // Rows for a commit that does not exist at all are refused too.
    let orphan = format!(
        "INSERT INTO jennydb.commit_adds (commit_id, node_id) VALUES ({}, {n})",
        id(0x77)
    );
    denied(&w.db, &w.mallory, &orphan).await;
    w.db.drop().await;
}

#[tokio::test]
async fn a_restored_transaction_id_does_not_reopen_a_commit() {
    // After a dump and restore the transaction counter starts again, so an old commit's
    // created_xid can equal a current transaction id. The start time must match as well.
    let Some(w) = world().await else { return };
    w.db.admin_sql(&format!("BEGIN; {} COMMIT;", new_commit(0x10, 0x20)))
        .await;
    let sql = format!(
        "BEGIN;
         UPDATE jennydb.commits SET created_xid = pg_current_xact_id() WHERE id = {c};
         INSERT INTO jennydb.commit_adds (commit_id, node_id) VALUES ({c}, {n});
         COMMIT;",
        c = id(0x10),
        n = id(0x21)
    );
    let e = w
        .admin
        .batch_for_tests(&sql)
        .await
        .expect_err("xid alone must not be enough");
    assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied);
    w.db.drop().await;
}

#[tokio::test]
async fn the_provenance_of_an_existing_node_cannot_be_rewritten() {
    let Some(w) = world().await else { return };
    let (n, p) = (id(0x30), id(0x31));
    let node = format!(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({n}, 3, 0, 1, '\\x00');
         INSERT INTO jennydb.nodes (id, kind) VALUES ({n}, 'lemma');"
    );
    // With its derivation sources, in one transaction: fine.
    batch_as(
        &w.db,
        &w.alice,
        &format!("BEGIN; {node} INSERT INTO jennydb.node_parents (child, ord, parent) VALUES ({n}, 0, {p}); COMMIT;"),
    )
    .await
    .unwrap();
    // Later, by anyone: refused.
    let late = format!(
        "INSERT INTO jennydb.node_parents (child, ord, parent) VALUES ({n}, 1, {})",
        id(0x32)
    );
    denied(&w.db, &w.mallory, &late).await;
    denied(&w.db, &w.alice, &late).await;
    w.db.drop().await;
}

#[tokio::test]
async fn agents_cannot_write_the_columns_the_database_stamps() {
    let Some(w) = world().await else { return };
    let (o, c) = (id(0x40), id(0x41));
    for sql in [
        format!(
            "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data, db_user) VALUES ({o}, 1, 0, 1, '\\x00', 'alice')"
        ),
        format!(
            "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data, created_at) VALUES ({o}, 1, 0, 1, '\\x00', now() - interval '1 year')"
        ),
        format!("INSERT INTO jennydb.nodes (id, kind, created_xid) VALUES ({o}, 'x', '1')"),
        format!("INSERT INTO jennydb.nodes (id, kind, created_at) VALUES ({o}, 'x', now())"),
        format!(
            "INSERT INTO jennydb.commits (id, author, generation, created_at, created_xid) VALUES ({c}, 'a', 1, now(), '1')"
        ),
        format!(
            "INSERT INTO jennydb.commits (id, author, generation, created_at, inserted_at) VALUES ({c}, 'a', 1, now(), now())"
        ),
        format!(
            "INSERT INTO jennydb.commits (id, author, generation, created_at, db_user) VALUES ({c}, 'a', 1, now(), 'alice')"
        ),
        format!(
            "INSERT INTO jennydb.merge_queue (source, source_commit, target, enqueued_by, status, result_commit) VALUES ('s', {ROOT}, 'main', 'alice', 'done', {ROOT})"
        ),
        format!(
            "INSERT INTO jennydb.merge_queue (source, source_commit, target, enqueued_by, db_user) VALUES ('s', {ROOT}, 'main', 'alice', 'alice')"
        ),
        "UPDATE jennydb.objects SET data = '\\x00'".to_owned(),
        "DELETE FROM jennydb.objects".to_owned(),
        "UPDATE jennydb.commits SET author = 'x'".to_owned(),
        "UPDATE jennydb.merge_queue SET status = 'done'".to_owned(),
        "DELETE FROM jennydb.audit_log".to_owned(),
        "TRUNCATE jennydb.commit_adds".to_owned(),
    ] {
        denied(&w.db, &w.mallory, &sql).await;
    }

    // What an agent does write is stamped with its own database role.
    batch_as(&w.db, &w.mallory, &format!(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({o}, 1, 0, 1, '\\x00');
         INSERT INTO jennydb.merge_queue (source, source_commit, target, policy, enqueued_by)
           VALUES ('agents/alice/t', {ROOT}, 'main', '{{\"default\":\"theirs\"}}', 'alice');"
    ))
    .await
    .unwrap();
    let who: String =
        w.db.query(&format!(
            "SELECT db_user FROM jennydb.objects WHERE id = {o}"
        ))
        .await[0]
            .get(0);
    assert_eq!(who, w.mallory);
    let row = &w
        .db
        .query("SELECT enqueued_by, db_user, status FROM jennydb.merge_queue")
        .await[0];
    assert_eq!(
        row.get::<_, String>(0),
        "alice",
        "the name the client typed"
    );
    assert_eq!(
        row.get::<_, String>(1),
        w.mallory,
        "the role that really did it"
    );
    assert_eq!(row.get::<_, String>(2), "queued");
    w.db.drop().await;
}

#[tokio::test]
async fn object_rows_must_be_self_consistent() {
    let Some(w) = world().await else { return };
    for sql in [
        // raw (codec 0) data whose length is not raw_size
        format!(
            "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({}, 1, 0, 5, '\\x00')",
            id(0x50)
        ),
        // a chunk larger than 65536 bytes
        format!(
            "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({}, 1, 1, 65537, '\\x00')",
            id(0x51)
        ),
    ] {
        let e = batch_as(&w.db, &w.alice, &sql).await.expect_err(&sql);
        assert_eq!(
            e.code().map(|c| c.code().to_owned()),
            Some("23514".to_owned()),
            "{sql}"
        );
    }
    w.db.drop().await;
}

#[tokio::test]
async fn agents_control_only_the_head_and_expiry_of_their_own_branches() {
    let Some(w) = world().await else { return };
    batch_as(
        &w.db,
        &w.alice,
        &format!("INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/alice/t', {ROOT})"),
    )
    .await
    .unwrap();
    for sql in [
        "UPDATE jennydb.refs SET legal_hold = true WHERE name = 'agents/alice/t'",
        "UPDATE jennydb.refs SET kind = 'tag' WHERE name = 'agents/alice/t'",
        "UPDATE jennydb.refs SET protected = true WHERE name = 'agents/alice/t'",
        "UPDATE jennydb.refs SET name = 'main2' WHERE name = 'agents/alice/t'",
        "UPDATE jennydb.refs SET created_at = now() WHERE name = 'agents/alice/t'",
    ] {
        denied(&w.db, &w.alice, sql).await;
    }
    denied(
        &w.db,
        &w.alice,
        &format!(
            "UPDATE jennydb.refs SET owner = '{}' WHERE name = 'agents/alice/t'",
            w.mallory
        ),
    )
    .await;
    // The head and the expiry are theirs to change.
    batch_as(&w.db, &w.alice, &format!(
        "UPDATE jennydb.refs SET commit_id = {ROOT}, updated_at = now(), expires_at = now() + interval '7 days'
         WHERE name = 'agents/alice/t'"
    ))
    .await
    .unwrap();

    // A tag never moves and no ref changes its name or kind, whoever asks.
    w.db.admin_sql(&format!(
        "INSERT INTO jennydb.refs (name, commit_id, kind) VALUES ('v1', {ROOT}, 'tag')"
    ))
    .await;
    w.db.admin_sql(&format!("BEGIN; {} COMMIT;", new_commit(0x10, 0x20)))
        .await;
    for sql in [
        format!(
            "UPDATE jennydb.refs SET commit_id = {} WHERE name = 'v1'",
            id(0x10)
        ),
        "UPDATE jennydb.refs SET kind = 'branch' WHERE name = 'v1'".to_owned(),
        "UPDATE jennydb.refs SET name = 'v2' WHERE name = 'v1'".to_owned(),
    ] {
        let e = w.db.execute_as_admin_expect_err(&sql).await;
        assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied, "{sql}");
    }
    w.db.drop().await;
}

#[tokio::test]
async fn a_lease_belongs_to_the_database_role_that_took_it() {
    let Some(w) = world().await else { return };
    let alice = w.db.store_as(&w.alice).await;
    let mallory = w.db.store_as(&w.mallory).await;

    let lease = alice
        .claim("task", "alice", 600)
        .await
        .unwrap()
        .expect("free");
    // Mallory types alice's holder name. Before the hardening this stole the lease.
    assert_eq!(mallory.claim("task", "alice", 600).await.unwrap(), None);
    assert!(!mallory.release("task", "alice").await.unwrap());
    let e = mallory
        .claim_or_fail("task", "mallory", 600)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::LeaseHeld);
    assert!(e.hint.starts_with("Held by alice until "), "{}", e.hint);
    for sql in [
        "UPDATE jennydb.leases SET holder = 'mallory' WHERE key = 'task'",
        "UPDATE jennydb.leases SET expires_at = now() - interval '1 hour' WHERE key = 'task'",
    ] {
        assert_eq!(w.db.execute_as(&w.mallory, sql).await.unwrap(), 0, "{sql}");
    }
    denied(&w.db, &w.mallory, "DELETE FROM jennydb.leases").await;
    assert_eq!(alice.lease("task").await.unwrap(), Some(lease));
    denied(
        &w.db,
        &w.mallory,
        "UPDATE jennydb.leases SET db_user = current_user WHERE key = 'task'",
    )
    .await;

    // The real holder extends and releases as before.
    assert!(alice.claim("task", "alice", 1200).await.unwrap().is_some());
    assert!(alice.release("task", "alice").await.unwrap());

    // An expired lease can be taken over by another role, which then fully owns it.
    alice.claim("stale", "alice", 600).await.unwrap().unwrap();
    w.db.admin_sql(
        "UPDATE jennydb.leases SET expires_at = now() - interval '1 second' WHERE key = 'stale'",
    )
    .await;
    assert_eq!(
        mallory
            .claim("stale", "mallory", 600)
            .await
            .unwrap()
            .unwrap()
            .holder,
        "mallory"
    );
    let who: String =
        w.db.query("SELECT db_user FROM jennydb.leases WHERE key = 'stale'")
            .await[0]
            .get(0);
    assert_eq!(who, w.mallory);
    assert_eq!(alice.claim("stale", "alice", 600).await.unwrap(), None);
    assert!(
        mallory
            .claim("stale", "mallory", 600)
            .await
            .unwrap()
            .is_some(),
        "the new holder extends"
    );
    assert!(mallory.release("stale", "mallory").await.unwrap());
    w.db.drop().await;
}

#[tokio::test]
async fn key_value_writes_are_stamped() {
    let Some(w) = world().await else { return };
    let alice = w.db.store_as(&w.alice).await;
    let mallory = w.db.store_as(&w.mallory).await;
    alice.kv_set("k", "1", 0, "alice").await.unwrap();
    // The store is shared, so mallory may write; but not under alice's database identity.
    mallory.kv_set("k", "2", 1, "alice").await.unwrap();
    let row = &w
        .db
        .query("SELECT updated_by, db_user FROM jennydb.kv WHERE key = 'k'")
        .await[0];
    assert_eq!(row.get::<_, String>(0), "alice");
    assert_eq!(row.get::<_, String>(1), w.mallory);
    denied(&w.db, &w.mallory, "UPDATE jennydb.kv SET db_user = 'x'").await;
    w.db.drop().await;
}

#[tokio::test]
async fn the_merger_moves_main_but_cannot_change_who_owns_what() {
    let Some(mut w) = world().await else { return };
    let merger =
        w.db.create_login_role("jdb_merger", "IN ROLE jennydb_merger")
            .await;
    batch_as(&w.db, &merger, &format!("BEGIN; {} UPDATE jennydb.refs SET commit_id = {}, updated_at = now() WHERE name = 'main'; COMMIT;", new_commit(0x10, 0x20), id(0x10)))
        .await
        .unwrap();
    let head: Vec<u8> =
        w.db.query("SELECT commit_id FROM jennydb.refs WHERE name = 'main'")
            .await[0]
            .get(0);
    assert_eq!(head, vec![0x10; 32]);
    for sql in [
        "UPDATE jennydb.refs SET protected = false WHERE name = 'main'",
        "UPDATE jennydb.refs SET owner = current_user WHERE name = 'main'",
        "UPDATE jennydb.refs SET legal_hold = true WHERE name = 'main'",
    ] {
        denied(&w.db, &merger, sql).await;
    }
    // The audit log names the merger.
    let actor: String =
        w.db.query("SELECT actor FROM jennydb.audit_log ORDER BY id DESC LIMIT 1")
            .await[0]
            .get(0);
    assert_eq!(actor, merger);
    assert!(w.admin.verify_audit_log().await.unwrap().broken.is_empty());
    w.db.drop().await;
}

#[tokio::test]
async fn changes_to_protection_and_ownership_are_audited() {
    let Some(w) = world().await else { return };
    let count = || async {
        w.db.query("SELECT count(*) FROM jennydb.audit_log WHERE ref_name = 'main'")
            .await[0]
            .get::<_, i64>(0)
    };
    assert_eq!(count().await, 1);
    w.db.admin_sql("UPDATE jennydb.refs SET protected = false WHERE name = 'main'")
        .await;
    w.db.admin_sql("UPDATE jennydb.refs SET legal_hold = true WHERE name = 'main'")
        .await;
    w.db.admin_sql(&format!(
        "UPDATE jennydb.refs SET owner = '{}' WHERE name = 'main'",
        w.alice
    ))
    .await;
    assert_eq!(count().await, 4, "each change left an entry");
    // An expiry change is routine and is not audited.
    w.db.admin_sql(
        "UPDATE jennydb.refs SET expires_at = now() + interval '1 day' WHERE name = 'main'",
    )
    .await;
    assert_eq!(count().await, 4);
    assert!(w.admin.verify_audit_log().await.unwrap().intact());
    w.db.drop().await;
}

#[tokio::test]
async fn hardening_also_holds_without_roles() {
    // --no-roles: no grants or row security, but the triggers still protect history.
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    store.init(InitOptions { no_roles: true }).await.unwrap();
    let e = db
        .execute_as_admin_expect_err(&format!(
            "INSERT INTO jennydb.commit_adds (commit_id, node_id) VALUES ({ROOT}, {})",
            id(0x66)
        ))
        .await;
    assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied);
    assert!(store.claim("task", "a", 60).await.unwrap().is_some());
    assert_eq!(store.claim("task", "b", 60).await.unwrap(), None);
    db.drop().await;
}
