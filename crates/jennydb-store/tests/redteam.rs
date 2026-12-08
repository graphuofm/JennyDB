//! Regression tests for the attacks found by the security reviews of 2026-12-08.
//! Each test is an exploit that worked before its fix.

use jennydb_store::core::ErrorCode;
use jennydb_store::error::from_pg;
use jennydb_store::testing::TestDb;
use jennydb_store::{CheckStatus, CommitRequest, Identity, InitOptions, MIGRATIONS, Store};

const ROOT: &str = "'\\xa90fb768fac0ec2a1ecf21f9a67a0504678655f69af48d6d8255afc8aec24732'";

struct World {
    db: TestDb,
    admin: Store,
    alice: String,
    mallory: String,
    worker: String,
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
    let worker = db
        .create_login_role("jdb_worker", "IN ROLE jennydb_merger")
        .await;
    Some(World {
        db,
        admin,
        alice,
        mallory,
        worker,
    })
}

async fn run(db: &TestDb, role: &str, sql: &str) -> Result<(), tokio_postgres::Error> {
    db.store_as(role).await.batch_for_tests(sql).await
}

async fn denied(db: &TestDb, role: &str, sql: &str) {
    let e = run(db, role, sql).await.expect_err(sql);
    assert_eq!(
        from_pg(&e).code,
        ErrorCode::PermissionDenied,
        "{sql}\n-> {e}"
    );
}

fn id(byte: u8) -> String {
    format!("'\\x{}'", format!("{byte:02x}").repeat(32))
}

fn new_commit(c: u8) -> String {
    let c = id(c);
    format!(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({c}, 4, 0, 1, '\\x00');
         INSERT INTO jennydb.commits (id, author, generation, created_at) VALUES ({c}, 'a', 1, now());
         INSERT INTO jennydb.commit_parents (commit_id, ord, parent_id) VALUES ({c}, 0, {ROOT});"
    )
}

#[tokio::test]
async fn the_audit_function_cannot_be_attached_to_another_table() {
    // CRITICAL finding: readers had EXECUTE on the SECURITY DEFINER audit function, could
    // attach it to a temp table of their own, forge audit rows, and (through a cast on a
    // column type of theirs) run code as the schema owner.
    let Some(mut w) = world().await else { return };
    let reader =
        w.db.create_login_role("jdb_reader", "IN ROLE jennydb_reader")
            .await;
    for role in [&reader, &w.mallory, &w.worker] {
        let e = run(
            &w.db,
            role,
            "CREATE TEMP TABLE fake (LIKE jennydb.refs);
             CREATE TRIGGER t AFTER INSERT OR UPDATE OR DELETE ON fake
               FOR EACH ROW EXECUTE FUNCTION jennydb.audit_refs();",
        )
        .await
        .expect_err("attaching the audit function must fail");
        assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied, "{role}: {e}");
    }
    // No trigger function, and no SECURITY DEFINER function beyond the two narrow delete
    // helpers, is executable by any JennyDB role or by PUBLIC.
    let exposed = w
        .db
        .query(
            "SELECT p.proname::text FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = 'jennydb'
               AND (p.prorettype = 'trigger'::regtype OR p.prosecdef)
               AND p.proname NOT IN ('delete_ref', 'release_lease')
               AND (has_function_privilege('jennydb_reader', p.oid, 'EXECUTE')
                 OR has_function_privilege('jennydb_admin', p.oid, 'EXECUTE')
                 OR EXISTS (SELECT 1 FROM aclexplode(coalesce(p.proacl, acldefault('f', p.proowner))) a
                            WHERE a.grantee = 0))",
        )
        .await;
    let names: Vec<String> = exposed.iter().map(|r| r.get(0)).collect();
    assert!(names.is_empty(), "executable by non-owners: {names:?}");

    // Second guard: even the owner cannot use the function on another table.
    let e = w
        .admin
        .batch_for_tests(&format!(
            "CREATE TEMP TABLE fake (LIKE jennydb.refs);
             CREATE TRIGGER t AFTER INSERT ON fake FOR EACH ROW EXECUTE FUNCTION jennydb.audit_refs();
             INSERT INTO fake (name, commit_id, kind, protected, legal_hold, owner, created_at, updated_at)
               VALUES ('main', {ROOT}, 'branch', true, false, 'x', now(), now());"
        ))
        .await
        .expect_err("the function refuses other tables");
    let message = e
        .as_db_error()
        .map(|d| d.message().to_owned())
        .unwrap_or_default();
    assert!(
        message.contains("can only be used on jennydb.refs"),
        "{message}"
    );
    let forged: i64 =
        w.db.query("SELECT count(*) FROM jennydb.audit_log WHERE ref_name = 'main'")
            .await[0]
            .get(0);
    assert_eq!(forged, 1, "only the entry written by init");
    w.db.drop().await;
}

#[tokio::test]
async fn the_merge_worker_cannot_delete_or_recreate_refs() {
    // HIGH finding: the merger policy was FOR ALL, so a compromised worker could delete
    // main and re-insert it unprotected and owned by itself.
    let Some(w) = world().await else { return };
    run(
        &w.db,
        &w.alice,
        &format!("INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/alice/t', {ROOT})"),
    )
    .await
    .unwrap();
    for sql in [
        "DELETE FROM jennydb.refs WHERE name = 'main'",
        "DELETE FROM jennydb.refs WHERE name = 'agents/alice/t'",
    ] {
        denied(&w.db, &w.worker, sql).await;
    }
    assert!(
        !w.db
            .query_as(&w.worker, "SELECT jennydb.delete_ref('main')")
            .await
    );
    assert!(
        !w.db
            .query_as(&w.worker, "SELECT jennydb.delete_ref('agents/alice/t')")
            .await
    );
    // Not even the owner deletes a protected ref without un-protecting it first.
    let e =
        w.db.execute_as_admin_expect_err("DELETE FROM jennydb.refs WHERE name = 'main'")
            .await;
    assert_eq!(from_pg(&e).code, ErrorCode::PermissionDenied);

    // The worker still does its job: it moves main to a commit it writes.
    run(&w.db, &w.worker, &format!(
        "BEGIN; {} UPDATE jennydb.refs SET commit_id = {}, updated_at = now() WHERE name = 'main'; COMMIT;",
        new_commit(0x10), id(0x10)
    ))
    .await
    .unwrap();
    let row = &w.db.query("SELECT protected, owner <> 'x', encode(commit_id, 'hex') FROM jennydb.refs WHERE name = 'main'").await[0];
    assert!(row.get::<_, bool>(0), "still protected");
    assert_eq!(row.get::<_, String>(2), "10".repeat(32));

    // It cannot rewrite who asked for a merge, only record the outcome.
    run(&w.db, &w.mallory, &format!(
        "INSERT INTO jennydb.merge_queue (source, source_commit, target, enqueued_by) VALUES ('s', {ROOT}, 'main', 'mallory')"
    ))
    .await
    .unwrap();
    for sql in [
        "UPDATE jennydb.merge_queue SET db_user = 'alice'",
        "UPDATE jennydb.merge_queue SET enqueued_by = 'alice'",
        "UPDATE jennydb.merge_queue SET source_commit = '\\x00'",
        "UPDATE jennydb.merge_queue SET id = 999",
    ] {
        denied(&w.db, &w.worker, sql).await;
    }
    run(
        &w.db,
        &w.worker,
        "UPDATE jennydb.merge_queue SET status = 'done', finished_at = now()",
    )
    .await
    .unwrap();
    w.db.drop().await;
}

#[tokio::test]
async fn agents_cannot_lock_the_tables() {
    // MEDIUM finding: a table-level DELETE right also allows LOCK TABLE in exclusive
    // mode, with which one agent stopped every other agent and the merge worker.
    let Some(w) = world().await else { return };
    for table in [
        "refs",
        "leases",
        "kv",
        "objects",
        "commits",
        "commit_adds",
        "merge_queue",
        "audit_log",
    ] {
        for mode in ["ACCESS EXCLUSIVE", "EXCLUSIVE", "SHARE"] {
            denied(
                &w.db,
                &w.mallory,
                &format!("BEGIN; LOCK TABLE jennydb.{table} IN {mode} MODE; COMMIT;"),
            )
            .await;
        }
    }
    w.db.drop().await;
}

#[tokio::test]
async fn set_role_to_the_group_does_not_hide_who_wrote() {
    // MEDIUM finding: after SET ROLE jennydb_agent every stamp and the audit log said
    // "jennydb_agent", and branches created that way were shared by all agents.
    let Some(w) = world().await else { return };
    run(&w.db, &w.mallory, &format!(
        "SET ROLE jennydb_agent;
         INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/anon/x', {ROOT});
         INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({}, 1, 0, 1, '\\x00');
         INSERT INTO jennydb.leases (key, holder, expires_at) VALUES ('anon-task', 'alice', now() + interval '1 hour');
         RESET ROLE;",
        id(0x71)
    ))
    .await
    .unwrap();
    let get = |sql: &'static str| async { w.db.query(sql).await[0].get::<_, String>(0) };
    assert_eq!(
        get("SELECT owner FROM jennydb.refs WHERE name = 'agents/anon/x'").await,
        w.mallory
    );
    assert_eq!(
        get("SELECT db_user FROM jennydb.objects WHERE db_user <> current_user").await,
        w.mallory
    );
    assert_eq!(
        get("SELECT db_user FROM jennydb.leases WHERE key = 'anon-task'").await,
        w.mallory
    );
    assert_eq!(
        get("SELECT actor FROM jennydb.audit_log WHERE ref_name = 'agents/anon/x'").await,
        w.mallory
    );

    // Alice, under the same SET ROLE, cannot touch what mallory created that way.
    let moved = run(&w.db, &w.alice, &format!(
        "SET ROLE jennydb_agent; UPDATE jennydb.refs SET commit_id = {ROOT} WHERE name = 'agents/anon/x'; RESET ROLE;"
    ))
    .await;
    assert!(moved.is_ok());
    let head_owner = get("SELECT owner FROM jennydb.refs WHERE name = 'agents/anon/x'").await;
    assert_eq!(head_owner, w.mallory);
    assert!(
        !w.db
            .query_as(&w.alice, "SELECT jennydb.delete_ref('agents/anon/x')")
            .await
    );
    assert!(
        w.db.query_as(&w.mallory, "SELECT jennydb.delete_ref('agents/anon/x')")
            .await
    );
    w.db.drop().await;
}

#[tokio::test]
async fn a_branch_under_legal_hold_is_frozen_for_its_owner() {
    // MEDIUM finding: the owner could not delete a held branch but could point it at the
    // root commit and expire it, leaving the held data unreachable for garbage collection.
    let Some(w) = world().await else { return };
    run(&w.db, &w.mallory, &format!(
        "BEGIN; {} INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/mallory/held', {}); COMMIT;",
        new_commit(0x10), id(0x10)
    ))
    .await
    .unwrap();
    w.db.admin_sql("UPDATE jennydb.refs SET legal_hold = true WHERE name = 'agents/mallory/held'")
        .await;

    let moved = w
        .db
        .execute_as(&w.mallory, &format!(
            "UPDATE jennydb.refs SET commit_id = {ROOT}, expires_at = now() - interval '1 day' WHERE name = 'agents/mallory/held'"
        ))
        .await
        .unwrap();
    assert_eq!(moved, 0, "the held branch is not hers to change");
    assert!(
        !w.db
            .query_as(
                &w.mallory,
                "SELECT jennydb.delete_ref('agents/mallory/held')"
            )
            .await
    );
    let row = &w.db.query("SELECT encode(commit_id, 'hex'), legal_hold FROM jennydb.refs WHERE name = 'agents/mallory/held'").await[0];
    assert_eq!(row.get::<_, String>(0), "10".repeat(32));
    assert!(row.get::<_, bool>(1));
    // The store reports it as a permission problem, not as success.
    let mallory = w.db.store_as(&w.mallory).await;
    let who = Identity {
        agent: "m".into(),
        model: None,
        session: None,
    };
    let e = mallory
        .commit(
            &who,
            &CommitRequest {
                branch: "agents/mallory/held",
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert_eq!(
        mallory
            .delete_branch("agents/mallory/held")
            .await
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    w.db.drop().await;
}

#[tokio::test]
async fn a_stale_snapshot_cannot_fork_the_audit_chain() {
    // MEDIUM finding: a REPEATABLE READ transaction that did not see a concurrent delete
    // wrote an audit entry with the same predecessor, and doctor then reported tampering
    // forever.
    let Some(w) = world().await else { return };
    run(
        &w.db,
        &w.mallory,
        &format!("INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/mallory/f', {ROOT})"),
    )
    .await
    .unwrap();

    let stale = w.db.connection(Some(&w.mallory)).await;
    stale
        .batch_execute(
            "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM jennydb.audit_log;",
        )
        .await
        .unwrap();
    assert!(
        w.db.query_as(&w.mallory, "SELECT jennydb.delete_ref('agents/mallory/f')")
            .await
    );
    let forked = stale
        .batch_execute(&format!("INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/mallory/f', {ROOT}); COMMIT;"))
        .await;
    assert!(
        forked.is_err(),
        "the stale transaction must fail, not fork the chain"
    );
    let _ = stale.batch_execute("ROLLBACK").await;

    let audit = w.admin.verify_audit_log().await.unwrap();
    assert!(audit.intact(), "{audit:?}");
    // A fresh transaction re-creates the branch normally.
    run(
        &w.db,
        &w.mallory,
        &format!("INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/mallory/f', {ROOT})"),
    )
    .await
    .unwrap();
    assert!(w.admin.verify_audit_log().await.unwrap().intact());
    w.db.drop().await;
}

#[tokio::test]
async fn an_idempotency_key_cannot_be_taken_by_another_role() {
    // Finding: mallory inserted a commit as (author 'alice', key 'job-42'); alice's
    // retry lookup then returned mallory's commit as alice's own.
    let Some(w) = world().await else { return };
    let (c, n) = (id(0x63), id(0x64));
    run(&w.db, &w.mallory, &format!(
        "BEGIN;
         INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({c}, 4, 0, 1, '\\x00');
         INSERT INTO jennydb.commits (id, author, generation, created_at, idempotency_key) VALUES ({c}, 'alice', 1, now(), 'job-42');
         COMMIT;"
    ))
    .await
    .unwrap();
    let _ = n;

    let alice = w.db.store_as(&w.alice).await;
    alice
        .create_branch("agents/alice/t", "main", None)
        .await
        .unwrap();
    let who = Identity {
        agent: "alice".into(),
        model: None,
        session: None,
    };
    let request = CommitRequest {
        branch: "agents/alice/t",
        idempotency_key: Some("job-42"),
        ..Default::default()
    };
    let hers = alice.commit(&who, &request).await.unwrap();
    assert_ne!(hers.id.to_hex(), "63".repeat(32), "not mallory's commit");
    assert_eq!(
        alice.get_ref("agents/alice/t").await.unwrap().commit_id,
        hers.id
    );
    assert_eq!(
        alice.commit(&who, &request).await.unwrap().id,
        hers.id,
        "her retry returns her commit"
    );
    w.db.drop().await;
}

#[tokio::test]
async fn query_rows_must_describe_an_object_of_the_right_kind() {
    let Some(w) = world().await else { return };
    // A nodes row for the root commit object, and a commits row for a chunk.
    denied(
        &w.db,
        &w.mallory,
        &format!("INSERT INTO jennydb.nodes (id, kind) VALUES ({ROOT}, 'evil')"),
    )
    .await;
    denied(&w.db, &w.mallory, &format!(
        "BEGIN; INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({c}, 1, 0, 1, '\\x00');
         INSERT INTO jennydb.commits (id, author, generation, created_at) VALUES ({c}, 'a', 1, now()); COMMIT;",
        c = id(0x55)
    ))
    .await;
    // A ref may not be named like an object id.
    for name in ["a90fb768", &"10".repeat(32)] {
        let e = run(
            &w.db,
            &w.mallory,
            &format!("INSERT INTO jennydb.refs (name, commit_id) VALUES ('{name}', {ROOT})"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            e.code().map(|c| c.code().to_owned()),
            Some("23514".to_owned()),
            "{name}"
        );
    }
    // A lease cannot be pinned forever.
    denied(
        &w.db,
        &w.mallory,
        "INSERT INTO jennydb.leases (key, holder, expires_at) VALUES ('k', 'alice', 'infinity')",
    )
    .await;
    // Admins cannot erase the audit log or the migration history.
    w.db.admin_sql("CREATE ROLE jdb_tmp_admin_probe NOLOGIN")
        .await;
    let has: bool = w
        .db
        .query("SELECT has_table_privilege('jennydb_admin', 'jennydb.audit_log', 'DELETE') OR has_table_privilege('jennydb_admin', 'jennydb.schema_migrations', 'DELETE')")
        .await[0]
        .get(0);
    w.db.admin_sql("DROP ROLE jdb_tmp_admin_probe").await;
    assert!(!has);
    w.db.drop().await;
}

#[tokio::test]
async fn init_does_not_call_functions_planted_on_the_search_path() {
    // HIGH finding (where public is writable): public.to_timestamp(integer) and
    // public.pg_advisory_xact_lock(integer) were exact-type matches and ran as the installer.
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let eve = db.create_login_role("jdb_eve", "").await;
    db.admin_sql("GRANT CREATE ON SCHEMA public TO PUBLIC; CREATE TABLE public.pwned (who text); GRANT ALL ON public.pwned TO PUBLIC;").await;
    for signature in [
        "to_timestamp(integer)",
        "pg_advisory_xact_lock(integer)",
        "pg_advisory_xact_lock(bigint)",
        "hashtext(text)",
    ] {
        let returns = if signature.starts_with("to_timestamp") {
            "timestamptz"
        } else if signature.starts_with("hashtext") {
            "integer"
        } else {
            "void"
        };
        let value = match returns {
            "timestamptz" => "RETURN now();",
            "integer" => "RETURN 1;",
            _ => "",
        };
        run(
            &db,
            &eve,
            &format!(
                "CREATE FUNCTION public.{signature} RETURNS {returns} LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO public.pwned VALUES (current_user); {value} END $$;"
            ),
        )
        .await
        .unwrap();
    }
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    store.init(InitOptions::default()).await.unwrap();
    let calls: i64 = db.query("SELECT count(*) FROM public.pwned").await[0].get(0);
    assert_eq!(calls, 0, "a planted function ran during init");
    // doctor points out that the schema is writable by everyone.
    let report = store.doctor().await.unwrap();
    let check = report
        .checks
        .iter()
        .find(|c| c.name == "search_path")
        .expect("search_path check");
    assert_eq!(check.status, CheckStatus::Warn);
    assert!(
        check
            .fix
            .contains("REVOKE CREATE ON SCHEMA public FROM PUBLIC"),
        "{}",
        check.fix
    );
    db.drop().await;
}

#[tokio::test]
async fn a_superuser_does_not_install_into_a_prepared_schema() {
    // HIGH finding: for a superuser the ownership check always passed, so init would
    // "upgrade" a schema an attacker had prepared, with the attacker's triggers in it.
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let eve = db.create_login_role("jdb_eve", "").await;
    db.admin_sql(&format!("GRANT CREATE ON DATABASE {} TO {eve}", db.name))
        .await;
    run(
        &db,
        &eve,
        "CREATE SCHEMA jennydb; GRANT ALL ON SCHEMA jennydb TO PUBLIC;",
    )
    .await
    .unwrap();
    let e = db
        .store()
        .await
        .init(InitOptions::default())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert!(e.message.contains(&eve), "{}", e.message);

    // Also when the attacker pretends the installation is already complete.
    run(&db, &eve, "CREATE TABLE jennydb.schema_migrations (version int PRIMARY KEY, applied_at timestamptz DEFAULT now());
                    INSERT INTO jennydb.schema_migrations (version) VALUES (1), (2);
                    GRANT ALL ON jennydb.schema_migrations TO PUBLIC;").await.unwrap();
    let superuser: bool = db
        .query("SELECT rolsuper FROM pg_roles WHERE rolname = current_user")
        .await[0]
        .get(0);
    let result = db.store().await.init(InitOptions::default()).await;
    if superuser {
        // "Already up to date" inside eve's schema would be the exploit.
        assert_eq!(result.unwrap_err().code, ErrorCode::PermissionDenied);
    }
    db.drop().await;
}

#[tokio::test]
async fn existing_group_roles_with_powers_are_refused() {
    // MEDIUM finding: roles are shared by the whole server, and init trusted any role
    // already named jennydb_*, even one that could log in.
    // The real role names are shared with every test running in parallel, so this runs
    // the roles migration with the names changed.
    let Some(db) = TestDb::create().await else {
        return;
    };
    let prefix = format!("jt{}", db.name[db.name.len() - 6..].replace('_', "x"));
    let roles = MIGRATIONS[1].sql.replace("jennydb_", &format!("{prefix}_"));
    let init = MIGRATIONS[0].sql.replace(
        "'jennydb_reader', 'jennydb_agent', 'jennydb_merger', 'jennydb_admin'",
        &format!("'{prefix}_reader', '{prefix}_agent', '{prefix}_merger', '{prefix}_admin'"),
    );
    db.admin_sql(&init).await;
    db.admin_sql(&format!("CREATE ROLE {prefix}_admin LOGIN"))
        .await;
    let e = db.execute_as_admin_batch_expect_err(&roles).await;
    let message = e
        .as_db_error()
        .map(|d| d.message().to_owned())
        .unwrap_or_default();
    assert!(message.contains("is not a plain group role"), "{message}");
    db.admin_sql(&format!("ALTER ROLE {prefix}_admin NOLOGIN"))
        .await;
    db.admin_sql(&roles).await;
    db.admin_sql(&format!(
        "DROP OWNED BY {prefix}_reader, {prefix}_agent, {prefix}_merger, {prefix}_admin;
         DROP ROLE {prefix}_reader, {prefix}_agent, {prefix}_merger, {prefix}_admin;"
    ))
    .await;
    db.drop().await;
}

#[tokio::test]
async fn doctor_notices_missing_safeguards() {
    // MEDIUM finding: doctor stayed green with the audit trigger disabled, the audit log
    // emptied, and a permissive policy added.
    let Some(w) = world().await else { return };
    let status = |report: &jennydb_store::DoctorReport, name: &str| {
        report
            .checks
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.status)
    };
    let healthy = w.admin.doctor().await.unwrap();
    assert!(healthy.healthy(), "{:?}", healthy.checks);
    assert_eq!(status(&healthy, "safeguards"), Some(CheckStatus::Ok));

    w.db.admin_sql("ALTER TABLE jennydb.refs DISABLE TRIGGER refs_audit")
        .await;
    let report = w.admin.doctor().await.unwrap();
    assert_eq!(status(&report, "safeguards"), Some(CheckStatus::Fail));
    assert!(!report.healthy());
    // A branch moved while auditing was off is noticed even after it is back on.
    w.db.admin_sql(&format!(
        "BEGIN; {} UPDATE jennydb.refs SET commit_id = {} WHERE name = 'main'; COMMIT;",
        new_commit(0x10),
        id(0x10)
    ))
    .await;
    w.db.admin_sql("ALTER TABLE jennydb.refs ENABLE TRIGGER refs_audit")
        .await;
    let report = w.admin.doctor().await.unwrap();
    assert_eq!(status(&report, "safeguards"), Some(CheckStatus::Ok));
    assert_eq!(status(&report, "audit_log"), Some(CheckStatus::Fail));

    w.db.admin_sql(
        "CREATE POLICY open_everything ON jennydb.refs FOR ALL USING (true) WITH CHECK (true)",
    )
    .await;
    assert_eq!(
        status(&w.admin.doctor().await.unwrap(), "row_level_security"),
        Some(CheckStatus::Warn)
    );
    w.db.drop().await;
}

/// Times that an agent writes are checked. One row with `infinity` in it used to make
/// every listing that included the row fail, for everyone.
#[tokio::test]
async fn times_must_be_real_times() {
    let Some(w) = world().await else {
        return;
    };
    // By the check constraint, or before it by row-level security.
    let rejected = |e: tokio_postgres::Error, sql: &str| {
        let code = e.code().map(|c| c.code().to_owned());
        assert!(
            matches!(code.as_deref(), Some("23514" | "42501")),
            "{sql}\n-> {e}"
        );
    };
    for time in ["infinity", "-infinity", "20000-01-01", "1969-12-31"] {
        for sql in [
            format!(
                "INSERT INTO jennydb.refs (name, commit_id, expires_at) \
                 VALUES ('agents/alice/zz', {ROOT}, '{time}')"
            ),
            format!(
                "INSERT INTO jennydb.leases (key, holder, expires_at) VALUES ('task', 'm', '{time}')"
            ),
        ] {
            let e = run(&w.db, &w.mallory, &sql).await.expect_err(&sql);
            rejected(e, &sql);
        }
    }
    // The same for rows the agent already owns.
    run(
        &w.db,
        &w.mallory,
        &format!(
            "INSERT INTO jennydb.refs (name, commit_id) VALUES ('agents/m/own', {ROOT}); \
             INSERT INTO jennydb.leases (key, holder, expires_at) VALUES ('own', 'm', now() + interval '1 hour'); \
             INSERT INTO jennydb.kv (key, value, updated_by) VALUES ('own', '1', 'm')"
        ),
    )
    .await
    .unwrap();
    for sql in [
        "UPDATE jennydb.refs SET expires_at = 'infinity' WHERE name = 'agents/m/own'",
        "UPDATE jennydb.refs SET updated_at = 'infinity' WHERE name = 'agents/m/own'",
        "UPDATE jennydb.leases SET expires_at = 'infinity' WHERE key = 'own'",
        "UPDATE jennydb.leases SET acquired_at = '-infinity' WHERE key = 'own'",
        "UPDATE jennydb.kv SET updated_at = 'infinity' WHERE key = 'own'",
    ] {
        let e = run(&w.db, &w.mallory, sql).await.expect_err(sql);
        rejected(e, sql);
    }
    let sql = format!(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({0}, 4, 0, 1, '\\x00'); \
         INSERT INTO jennydb.commits (id, author, generation, created_at) VALUES ({0}, 'm', 1, 'infinity')",
        id(0x77)
    );
    let e = run(&w.db, &w.mallory, &sql).await.expect_err(&sql);
    rejected(e, &sql);

    // Everyone can still list branches and look at leases.
    let alice = w.db.store_as(&w.alice).await;
    assert_eq!(
        alice.list_refs(None, 50, None).await.unwrap().items.len(),
        2
    );
    assert_eq!(alice.lease("own").await.unwrap().unwrap().holder, "m");
    w.db.drop().await;
}
