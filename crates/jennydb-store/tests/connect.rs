//! T1 smoke test: the test suite can reach a real Postgres, and connection failures
//! are reported with the right code.
//!
//! The URL comes from `JENNYDB_TEST_URL` (the default in `.cargo/config.toml` points at
//! the database started by `docker compose up -d`).

use jennydb_store::Store;
use jennydb_store::core::ErrorCode;
use jennydb_store::error::from_pg;
use jennydb_store::testing::TestDb;

#[tokio::test]
async fn test_database_is_reachable_and_supported() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let rows = db
        .query("SELECT current_setting('server_version_num')::int")
        .await;
    let version: i32 = rows[0].get(0);
    assert!(
        version >= 150_000,
        "Postgres 15 or newer is required, found {version}"
    );
    db.drop().await;
}

#[tokio::test]
async fn unreachable_server_is_connection_failed() {
    // Port 1 is never a Postgres server.
    let e = Store::connect("postgresql://jennydb:topsecret@127.0.0.1:1/jennydb?connect_timeout=2")
        .await
        .err()
        .expect("must not connect");
    assert_eq!(e.code, ErrorCode::ConnectionFailed);
    assert_eq!(
        e.hint,
        "Check JENNYDB_URL and that the database is reachable."
    );
    assert!(
        !format!("{e}").contains("topsecret"),
        "the password must never be shown: {e}"
    );
}

#[tokio::test]
async fn missing_database_is_connection_failed() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let conn = db
        .conn_string(None)
        .replace(&db.name, "jennydb_no_such_database");
    let e = Store::connect(&conn).await.err().expect("must not connect");
    assert_eq!(e.code, ErrorCode::ConnectionFailed);
    db.drop().await;
}

#[tokio::test]
async fn bad_connection_strings_are_rejected_without_leaking_them() {
    let e = Store::connect("postgresql://u:topsecret@host/db?sslmode=sometimes")
        .await
        .err()
        .unwrap();
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    let e = Store::connect("postgresql://u:topsecret@host:port/db")
        .await
        .err()
        .unwrap();
    assert_eq!(e.code, ErrorCode::ConnectionFailed);
    assert!(!format!("{e}").contains("topsecret"));
}

/// SPEC A.17: a command that prints the password, for short-lived tokens.
#[cfg(unix)]
#[tokio::test]
async fn password_commands_print_tokens_that_are_never_shown() {
    use jennydb_store::PasswordCommand;
    let dir = std::env::temp_dir().join(format!("jennydb-pw-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let count = dir.join("count");
    let _ = std::fs::remove_file(&count);

    // The last line break is not part of the password; the command runs once and its
    // answer is reused for a while.
    let command = PasswordCommand::new(format!(
        "echo run >> '{}'; echo 'tok en=1'",
        count.display()
    ));
    assert_eq!(command.fresh().await.unwrap(), "tok en=1");
    assert_eq!(command.fresh().await.unwrap(), "tok en=1");
    assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1);

    // Failures say why, from standard error, and never show standard output.
    let e = PasswordCommand::new("echo SECRET-TOKEN; echo 'not logged in' >&2; exit 3".into())
        .fresh()
        .await
        .unwrap_err();
    assert_eq!(e.code, jennydb_store::core::ErrorCode::ConnectionFailed);
    assert!(e.message.contains("not logged in"), "{}", e.message);
    assert!(!format!("{} {}", e.message, e.hint).contains("SECRET-TOKEN"));
    assert!(e.hint.contains("JENNYDB_PASSWORD_COMMAND"));
    let e = PasswordCommand::new("true".into())
        .fresh()
        .await
        .unwrap_err();
    assert!(e.message.contains("printed nothing"), "{}", e.message);
    let e = PasswordCommand::new("no-such-command-jennydb-test".into())
        .fresh()
        .await
        .unwrap_err();
    assert_eq!(e.code, jennydb_store::core::ErrorCode::ConnectionFailed);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// SPEC A.19: what a client sees behind a transaction-mode pooler that does not track
/// prepared statements. The two errors are produced on Postgres itself here.
#[tokio::test]
async fn lost_prepared_statements_point_at_the_pooler() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    for sql in [
        "EXECUTE not_there",
        "PREPARE twice AS SELECT 1; PREPARE twice AS SELECT 1",
    ] {
        let e = from_pg(&db.execute_as_admin_batch_expect_err(sql).await);
        assert_eq!(e.code, ErrorCode::ConnectionFailed, "{sql}: {e:?}");
        assert!(e.message.contains("connection pooler"), "{}", e.message);
        assert!(e.hint.contains("max_prepared_statements"), "{}", e.hint);
    }
    db.drop().await;
}
