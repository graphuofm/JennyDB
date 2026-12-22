//! T5: migrations, `init`, `doctor`, roles and row-level security, on a real Postgres.

use jennydb_store::core::{Commit, ErrorCode};
use jennydb_store::testing::TestDb;
use jennydb_store::{CheckStatus, DoctorReport, InitOptions, error::from_pg};

/// The root commit id from testdata/vectors/commit_root.json.
const ROOT_ID: &str = "a90fb768fac0ec2a1ecf21f9a67a0504678655f69af48d6d8255afc8aec24732";

fn status_of(report: &DoctorReport, name: &str) -> CheckStatus {
    report
        .checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no check named {name}: {:?}", report.checks))
        .status
}

#[tokio::test]
async fn init_twice_is_fine_and_the_root_commit_is_the_vector() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;

    let first = store.init(InitOptions::default()).await.unwrap();
    assert_eq!(first.applied, vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(first.schema_versions, vec![1, 2, 3, 4, 5, 6]);
    assert!(first.roles);
    assert_eq!(first.root_commit, ROOT_ID);
    assert_eq!(Commit::root().id().unwrap().to_hex(), ROOT_ID);

    let second = store.init(InitOptions::default()).await.unwrap();
    assert!(second.applied.is_empty(), "nothing left to apply");
    assert_eq!(second.root_commit, ROOT_ID);
    store.ensure_ready().await.unwrap();

    let rows = db
        .query(
            "SELECT encode(r.commit_id, 'hex'), r.protected, r.kind, c.author, c.generation, \
                    extract(epoch FROM c.created_at)::float8, o.kind, encode(o.data, 'hex'), \
                    (SELECT count(*) FROM jennydb.refs), (SELECT count(*) FROM jennydb.commits) \
             FROM jennydb.refs r JOIN jennydb.commits c ON c.id = r.commit_id \
             JOIN jennydb.objects o ON o.id = c.id WHERE r.name = 'main'",
        )
        .await;
    let row = &rows[0];
    assert_eq!(row.get::<_, String>(0), ROOT_ID);
    assert!(row.get::<_, bool>(1), "main is protected");
    assert_eq!(row.get::<_, String>(2), "branch");
    assert_eq!(row.get::<_, String>(3), "jennydb");
    assert_eq!(row.get::<_, i64>(4), 0);
    assert_eq!(row.get::<_, f64>(5), 0.0);
    assert_eq!(row.get::<_, i16>(6), 4);
    assert_eq!(row.get::<_, String>(7), "a4008004676a656e6e79646206000700");
    assert_eq!(
        (row.get::<_, i64>(8), row.get::<_, i64>(9)),
        (1, 1),
        "one ref, one commit"
    );
    db.drop().await;
}

#[tokio::test]
async fn uninitialized_database_says_so() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    let e = store.ensure_ready().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::NotInitialized);
    assert_eq!(e.hint, "Ask an admin to run `jennydb init`.");

    let report = store.doctor().await.unwrap();
    assert_eq!(status_of(&report, "schema"), CheckStatus::Fail);
    assert_eq!(
        report.error.as_ref().unwrap().code,
        ErrorCode::NotInitialized
    );

    // A query against the missing schema maps to the same code.
    let rows = db.store().await;
    drop(rows);
    let err = db
        .execute_as_admin_expect_err("SELECT 1 FROM jennydb.refs")
        .await;
    assert_eq!(from_pg(&err).code, ErrorCode::NotInitialized);
    db.drop().await;
}

#[tokio::test]
async fn no_roles_then_roles() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;

    let report = store.init(InitOptions { no_roles: true }).await.unwrap();
    assert_eq!(report.applied, vec![1, 3, 4, 5, 6]);
    assert!(!report.roles);
    store.ensure_ready().await.unwrap();
    let rls: bool = db
        .query("SELECT relrowsecurity FROM pg_class WHERE oid = 'jennydb.refs'::regclass")
        .await[0]
        .get(0);
    assert!(!rls, "row-level security is off without roles");

    // doctor must warn about it (SPEC 5.3).
    let doctor = store.doctor().await.unwrap();
    assert!(doctor.healthy());
    assert_eq!(status_of(&doctor, "roles"), CheckStatus::Warn);

    // Running --no-roles again changes nothing; a plain init adds the roles later.
    assert!(
        store
            .init(InitOptions { no_roles: true })
            .await
            .unwrap()
            .applied
            .is_empty()
    );
    let upgraded = store.init(InitOptions::default()).await.unwrap();
    assert_eq!(upgraded.applied, vec![2]);
    assert!(upgraded.roles);
    assert_eq!(
        status_of(&store.doctor().await.unwrap(), "roles"),
        CheckStatus::Ok
    );
    db.drop().await;
}

#[tokio::test]
async fn concurrent_inits_do_not_collide() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let store = db.store().await;
        tasks.push(tokio::spawn(async move {
            store.init(InitOptions::default()).await
        }));
    }
    let mut applied = Vec::new();
    for task in tasks {
        applied.extend(task.await.unwrap().unwrap().applied);
    }
    applied.sort();
    assert_eq!(
        applied,
        vec![1, 2, 3, 4, 5, 6],
        "each migration ran exactly once"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_second_database_on_the_same_server_initializes() {
    // Roles belong to the whole server: the second database finds them already there.
    let (Some(a), Some(b)) = (TestDb::create().await, TestDb::create().await) else {
        return;
    };
    for db in [&a, &b] {
        let report = db.store().await.init(InitOptions::default()).await.unwrap();
        assert_eq!(report.applied, vec![1, 2, 3, 4, 5, 6]);
    }
    a.drop().await;
    b.drop().await;
}

#[tokio::test]
async fn init_works_without_superuser() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let installer = db.create_login_role("jdb_installer", "CREATEROLE").await;
    db.give_database_to(&installer).await;
    let store = db.store_as(&installer).await;
    let is_super: bool = db
        .query(&format!(
            "SELECT rolsuper FROM pg_roles WHERE rolname = '{installer}'"
        ))
        .await[0]
        .get(0);
    assert!(!is_super);

    let report = store.init(InitOptions::default()).await.unwrap();
    assert_eq!(report.applied, vec![1, 2, 3, 4, 5, 6]);
    let doctor = store.doctor().await.unwrap();
    assert!(doctor.healthy(), "{:?}", doctor.checks);
    // The installer owns the tables, so doctor points out that it bypasses RLS.
    assert_eq!(status_of(&doctor, "privileges"), CheckStatus::Warn);
    db.drop().await;
}

#[tokio::test]
async fn init_refuses_a_schema_owned_by_someone_else() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let installer = db.create_login_role("jdb_installer", "CREATEROLE").await;
    let squatter = db.create_login_role("jdb_squatter", "").await;
    db.give_database_to(&installer).await;
    db.admin_sql(&format!(
        "GRANT CREATE ON DATABASE {} TO {squatter}",
        db.name
    ))
    .await;
    db.execute_as(&squatter, "CREATE SCHEMA jennydb")
        .await
        .unwrap();

    let e = db
        .store_as(&installer)
        .await
        .init(InitOptions::default())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert!(e.message.contains(&squatter), "{}", e.message);
    db.drop().await;
}

#[tokio::test]
async fn a_newer_schema_is_a_mismatch() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    db.admin_sql("INSERT INTO jennydb.schema_migrations (version) VALUES (99)")
        .await;

    for e in [
        store.ensure_ready().await.unwrap_err(),
        store.init(InitOptions::default()).await.unwrap_err(),
    ] {
        assert_eq!(e.code, ErrorCode::SchemaMismatch);
        assert!(
            e.hint
                .starts_with("Database is at version 99, this client supports 1"),
            "{}",
            e.hint
        );
    }
    let doctor = store.doctor().await.unwrap();
    assert_eq!(status_of(&doctor, "schema"), CheckStatus::Fail);
    assert_eq!(doctor.error.unwrap().code, ErrorCode::SchemaMismatch);
    db.drop().await;
}

#[tokio::test]
async fn doctor_on_a_healthy_database() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let admin = db.store().await;
    admin.init(InitOptions::default()).await.unwrap();

    let report = admin.doctor().await.unwrap();
    assert!(report.healthy(), "{:?}", report.checks);
    for name in [
        "postgres_version",
        "schema",
        "root_commit",
        "main_branch",
        "roles",
        "row_level_security",
        "audit_log",
    ] {
        assert_eq!(
            status_of(&report, name),
            CheckStatus::Ok,
            "{name}: {:?}",
            report.checks
        );
    }
    assert_eq!(
        status_of(&report, "privileges"),
        CheckStatus::Warn,
        "the admin bypasses RLS"
    );
    for check in &report.checks {
        assert_eq!(
            check.fix.is_empty(),
            check.status == CheckStatus::Ok,
            "{check:?}"
        );
    }

    // An agent connection is subject to row-level security.
    let agent = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let report = db.store_as(&agent).await.doctor().await.unwrap();
    assert!(report.healthy(), "{:?}", report.checks);
    assert_eq!(status_of(&report, "privileges"), CheckStatus::Ok);
    db.drop().await;
}

#[tokio::test]
async fn doctor_notices_damage() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();

    db.admin_sql("UPDATE jennydb.refs SET protected = false WHERE name = 'main'")
        .await;
    assert_eq!(
        status_of(&store.doctor().await.unwrap(), "main_branch"),
        CheckStatus::Warn
    );

    db.admin_sql("ALTER TABLE jennydb.refs DISABLE ROW LEVEL SECURITY")
        .await;
    assert_eq!(
        status_of(&store.doctor().await.unwrap(), "row_level_security"),
        CheckStatus::Warn
    );

    // A root commit whose bytes do not hash to its id.
    db.admin_sql(&format!(
        "UPDATE jennydb.objects SET data = '\\x00', raw_size = 1 WHERE id = '\\x{ROOT_ID}'"
    ))
    .await;
    let report = store.doctor().await.unwrap();
    assert_eq!(status_of(&report, "root_commit"), CheckStatus::Fail);
    assert_eq!(report.error.unwrap().code, ErrorCode::CorruptObject);
    db.drop().await;
}

#[tokio::test]
async fn agents_own_their_branches_and_cannot_touch_main() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    db.store().await.init(InitOptions::default()).await.unwrap();
    let alice = db
        .create_login_role("jdb_alice", "IN ROLE jennydb_agent")
        .await;
    let mallory = db
        .create_login_role("jdb_mallory", "IN ROLE jennydb_agent")
        .await;
    let reader = db
        .create_login_role("jdb_reader", "IN ROLE jennydb_reader")
        .await;
    let root = format!("'\\x{ROOT_ID}'");

    // An agent can create, move and delete its own branch. (With the audit trigger
    // exactly as printed in the spec this failed: agents may not write audit_log.)
    let created = db
        .execute_as(
            &alice,
            &format!(
                "INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/alice/t1', {root})"
            ),
        )
        .await
        .unwrap();
    assert_eq!(created, 1);
    let owner: String = db
        .query("SELECT owner FROM jennydb.refs WHERE name = 'agents/alice/t1'")
        .await[0]
        .get(0);
    assert_eq!(owner, alice);
    let moved = db
        .execute_as(&alice, &format!("UPDATE jennydb.refs SET commit_id = {root}, updated_at = now() WHERE name = 'agents/alice/t1'"))
        .await
        .unwrap();
    assert_eq!(moved, 1);

    // Row-level security hides other people's rows from writes: zero rows, no error.
    let move_main = format!("UPDATE jennydb.refs SET commit_id = {root} WHERE name = 'main'");
    assert_eq!(db.execute_as(&alice, &move_main).await.unwrap(), 0);
    let move_hers =
        format!("UPDATE jennydb.refs SET commit_id = {root} WHERE name = 'agents/alice/t1'");
    assert_eq!(db.execute_as(&mallory, &move_hers).await.unwrap(), 0);

    // Agents have no DELETE on the table at all (it would also let them lock it); they
    // delete through jennydb.delete_ref, which only removes the caller's own branches.
    let e = db
        .execute_as(
            &alice,
            "DELETE FROM jennydb.refs WHERE name = 'agents/alice/t1'",
        )
        .await
        .unwrap_err();
    assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied);
    assert!(
        !db.query_as(&alice, "SELECT jennydb.delete_ref('main')")
            .await,
        "main is protected"
    );
    assert!(
        !db.query_as(&mallory, "SELECT jennydb.delete_ref('agents/alice/t1')")
            .await,
        "not hers"
    );

    // Creating a protected branch, a tag, or a branch owned by someone else is refused.
    for sql in [
        format!(
            "INSERT INTO jennydb.refs (name, commit_id, protected) VALUES ('sneaky', {root}, true)"
        ),
        format!("INSERT INTO jennydb.refs (name, commit_id, kind) VALUES ('v1', {root}, 'tag')"),
        format!(
            "INSERT INTO jennydb.refs (name, commit_id, owner) VALUES ('agents/x', {root}, '{alice}')"
        ),
        "UPDATE jennydb.refs SET protected = true WHERE name = 'agents/alice/t1'".to_owned(),
    ] {
        let who = if sql.contains("owner") {
            &mallory
        } else {
            &alice
        };
        let e = db.execute_as(who, &sql).await.expect_err(&sql);
        assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied, "{sql}");
    }

    // Readers cannot write; nobody but the installer can write the audit log.
    let e = db
        .execute_as(
            &reader,
            &format!("INSERT INTO jennydb.refs (name, commit_id) VALUES ('r', {root})"),
        )
        .await
        .unwrap_err();
    assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied);
    for sql in [
        "INSERT INTO jennydb.audit_log (ref_name, action, hash) VALUES ('main', 'update', '\\x00')",
        "DELETE FROM jennydb.audit_log",
        "UPDATE jennydb.audit_log SET actor = 'nobody'",
        "SELECT jennydb.audit_refs()",
    ] {
        let e = db.execute_as(&alice, sql).await.expect_err(sql);
        assert!(e.as_db_error().is_some(), "{sql}: {e}");
    }

    assert!(
        db.query_as(&alice, "SELECT jennydb.delete_ref('agents/alice/t1')")
            .await
    );
    assert!(
        db.query("SELECT 1 FROM jennydb.refs WHERE name = 'agents/alice/t1'")
            .await
            .is_empty()
    );
    db.drop().await;
}

#[tokio::test]
async fn the_audit_log_records_who_and_verifies_in_any_session() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    let alice = db
        .create_login_role("jdb_alice", "IN ROLE jennydb_agent")
        .await;
    let root = format!("'\\x{ROOT_ID}'");

    db.execute_as(
        &alice,
        &format!("INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/alice/t', {root})"),
    )
    .await
    .unwrap();
    db.execute_as(
        &alice,
        &format!("UPDATE jennydb.refs SET commit_id = {root} WHERE name = 'agents/alice/t'"),
    )
    .await
    .unwrap();
    assert!(
        db.query_as(&alice, "SELECT jennydb.delete_ref('agents/alice/t')")
            .await
    );
    // An admin acting through SET ROLE is recorded as that role, as current_user would be.
    db.admin_sql(&format!(
        "SET ROLE {alice}; INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/alice/u', {root}); RESET ROLE"
    ))
    .await;

    let rows = db
        .query(
            "SELECT ref_name, action, actor, prev_hash IS NULL FROM jennydb.audit_log ORDER BY id",
        )
        .await;
    let log: Vec<(String, String, String, bool)> = rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    let installer = log[0].2.clone();
    assert_eq!(
        log[0],
        ("main".into(), "insert".into(), installer.clone(), true)
    );
    assert_ne!(installer, alice);
    assert_eq!(
        log[1],
        (
            "agents/alice/t".into(),
            "insert".into(),
            alice.clone(),
            true
        )
    );
    assert_eq!(
        log[2],
        (
            "agents/alice/t".into(),
            "update".into(),
            alice.clone(),
            false
        )
    );
    assert_eq!(
        log[3],
        (
            "agents/alice/t".into(),
            "delete".into(),
            alice.clone(),
            false
        )
    );
    assert_eq!(
        log[4],
        (
            "agents/alice/u".into(),
            "insert".into(),
            alice.clone(),
            true
        )
    );

    // The chain verifies, whatever the session's time zone or date style.
    let ok = store.verify_audit_log().await.unwrap();
    assert_eq!((ok.entries, ok.broken.len()), (5, 0));
    db.admin_sql(&format!(
        "ALTER DATABASE {} SET TimeZone = 'Asia/Shanghai'",
        db.name
    ))
    .await;
    db.admin_sql(&format!(
        "ALTER DATABASE {} SET DateStyle = 'German, DMY'",
        db.name
    ))
    .await;
    let other_session = db.store().await;
    assert!(
        other_session
            .verify_audit_log()
            .await
            .unwrap()
            .broken
            .is_empty()
    );

    // Editing an entry, or removing one from the middle, is detected.
    db.admin_sql("UPDATE jennydb.audit_log SET actor = 'someone-else' WHERE id = 2")
        .await;
    assert_eq!(store.verify_audit_log().await.unwrap().broken, vec![2]);
    db.admin_sql(&format!(
        "UPDATE jennydb.audit_log SET actor = '{alice}' WHERE id = 2"
    ))
    .await;
    assert!(store.verify_audit_log().await.unwrap().broken.is_empty());
    db.admin_sql("DELETE FROM jennydb.audit_log WHERE id = 3")
        .await;
    assert_eq!(store.verify_audit_log().await.unwrap().broken, vec![4]);
    let doctor = store.doctor().await.unwrap();
    assert_eq!(status_of(&doctor, "audit_log"), CheckStatus::Fail);
    assert!(!doctor.healthy());
    db.drop().await;
}
