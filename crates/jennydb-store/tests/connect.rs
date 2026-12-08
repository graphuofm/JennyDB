//! T1 smoke test: the test suite can reach a real Postgres, and connection failures
//! are reported with the right code.
//!
//! The URL comes from `JENNYDB_TEST_URL` (the default in `.cargo/config.toml` points at
//! the database started by `docker compose up -d`).

use jennydb_store::Store;
use jennydb_store::core::ErrorCode;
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
