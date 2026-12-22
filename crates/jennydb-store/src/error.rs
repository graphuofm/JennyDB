//! Postgres errors mapped to the JennyDB error codes (SPEC section 10).
//!
//! Nothing here ever puts the connection string into a message: it can hold a password.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use jennydb_core::{Error, ErrorCode};

/// The mapping table: SQLSTATE to error code. `None` means "not a known user-facing
/// condition", which is reported as `INTERNAL`.
///
/// | SQLSTATE | Meaning | Code |
/// |---|---|---|
/// | `42501` | insufficient privilege, including row-level security | `PERMISSION_DENIED` |
/// | `3F000` | schema does not exist | `NOT_INITIALIZED` |
/// | `42P01` | table does not exist | `NOT_INITIALIZED` |
/// | `08xxx` | connection exception | `CONNECTION_FAILED` |
/// | `28xxx` | invalid authorization (wrong user or password) | `CONNECTION_FAILED` |
/// | `3D000` | database does not exist | `CONNECTION_FAILED` |
/// | `53300` | too many connections | `CONNECTION_FAILED` |
/// | `57P01`–`57P03` | server shutting down or starting up | `CONNECTION_FAILED` |
/// | `26000`, `42P05` | prepared statement missing, or already there | `CONNECTION_FAILED` (a pooler) |
/// | `55P03`, `57014`, `40P01`, `40001` | lock timeout, cancelled, deadlock | `REF_CONFLICT` (retry) |
/// | `22021`, `22003`, `22008` | text or number Postgres cannot store | `INVALID_ARGUMENT` |
pub fn code_for_sqlstate(sqlstate: &str) -> Option<ErrorCode> {
    match sqlstate {
        "42501" => Some(ErrorCode::PermissionDenied),
        "3F000" | "42P01" => Some(ErrorCode::NotInitialized),
        "3D000" | "53300" | "57P01" | "57P02" | "57P03" => Some(ErrorCode::ConnectionFailed),
        // See `pooler_loses_statements`.
        "26000" | "42P05" => Some(ErrorCode::ConnectionFailed),
        // A lock was not granted in time, the statement was cancelled, or Postgres broke
        // a deadlock: someone else is in the way, and trying again is the answer.
        "55P03" | "57014" | "40P01" | "40001" => Some(ErrorCode::RefConflict),
        // Text Postgres cannot store (a NUL character), or a number or time out of range.
        "22021" | "22003" | "22008" => Some(ErrorCode::InvalidArgument),
        s if s.starts_with("08") || s.starts_with("28") => Some(ErrorCode::ConnectionFailed),
        _ => None,
    }
}

pub fn not_initialized() -> Error {
    Error::new(
        ErrorCode::NotInitialized,
        "This database has no jennydb schema.",
        "Ask an admin to run `jennydb init`.",
    )
}

pub fn connection_failed(detail: impl fmt::Display) -> Error {
    Error::new(
        ErrorCode::ConnectionFailed,
        format!("Cannot connect to Postgres: {detail}."),
        "Check JENNYDB_URL and that the database is reachable.",
    )
}

/// The server does not know a statement this client prepared, or already has one of that
/// name. JennyDB never causes that itself: a connection pooler has moved the client to
/// another server connection without carrying its prepared statements along (SPEC A.19).
pub fn pooler_loses_statements(detail: impl fmt::Display) -> Error {
    Error::new(
        ErrorCode::ConnectionFailed,
        format!("The connection pooler in front of Postgres loses prepared statements: {detail}."),
        "In PgBouncer 1.21 or newer set max_prepared_statements = 200, or use \
         pool_mode = session, or point JENNYDB_URL at Postgres itself.",
    )
}

/// Someone else holds a lock this call needed, and it was not released in time.
///
/// SPEC-GAP: section 10 has no code for "busy, try again". `REF_CONFLICT` is the
/// closest: it is the code of the concurrency group whose remedy is to retry.
pub fn busy(detail: impl fmt::Display) -> Error {
    Error::new(
        ErrorCode::RefConflict,
        format!("The database is busy: {detail}."),
        "Another transaction holds a lock (a merge, a garbage collection, or a session \
         that has not finished). Retry in a moment; writes are safe to retry.",
    )
}

pub fn permission_denied(detail: impl fmt::Display) -> Error {
    Error::new(
        ErrorCode::PermissionDenied,
        format!("Permission denied: {detail}."),
        "You can only write branches you own. Use jennydb_branch to get yours.",
    )
}

pub fn schema_mismatch(db_version: i32, min: i32, max: i32) -> Error {
    Error::new(
        ErrorCode::SchemaMismatch,
        format!("Database schema version {db_version} is not supported by this client."),
        format!(
            "Database is at version {db_version}, this client supports {min}\u{2013}{max}. \
             Upgrade the client or run `jennydb init`."
        ),
    )
}

/// `SCHEMA_MISMATCH` for a feature whose migration the database does not have yet.
pub fn needs_upgrade(feature: &str, version: i32) -> Error {
    Error::new(
        ErrorCode::SchemaMismatch,
        format!(
            "This database does not have schema migration {version} yet, which {feature} needs."
        ),
        "Ask the owner of the jennydb schema to run `jennydb init`; it adds the migration and \
         changes no data. Everything else keeps working meanwhile.",
    )
}

/// `INTERNAL`, with a reference id the user can quote when reporting it.
pub fn internal(detail: impl fmt::Display) -> Error {
    let request_id = new_request_id();
    Error::new(
        ErrorCode::Internal,
        format!("Unexpected error: {detail}."),
        format!("Unexpected error (ref {request_id}). Report it; retrying may not help."),
    )
}

/// A short id that is unique enough to find one failure in logs.
fn new_request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = nanos ^ ((std::process::id() as u64) << 32) ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    format!("{:012x}", mixed & 0xffff_ffff_ffff)
}

/// Builds the error for a failure that came with a SQLSTATE.
fn from_sqlstate(sqlstate: &str, message: &str) -> Error {
    match code_for_sqlstate(sqlstate) {
        _ if matches!(sqlstate, "26000" | "42P05")
            // Another client's statement of the same name, with other parameters.
            || (sqlstate == "08P01" && message.starts_with("bind message supplies")) =>
        {
            pooler_loses_statements(message)
        }
        Some(ErrorCode::PermissionDenied) => permission_denied(message),
        Some(ErrorCode::NotInitialized) => not_initialized(),
        Some(ErrorCode::ConnectionFailed) => connection_failed(message),
        Some(ErrorCode::RefConflict) => busy(message),
        Some(ErrorCode::InvalidArgument) => Error::invalid_argument(
            "input",
            if sqlstate == "22021" {
                "text must not contain the NUL character"
            } else {
                "a number or a time is out of range"
            },
        ),
        _ => internal(format_args!("{message} (SQLSTATE {sqlstate})")),
    }
}

/// Maps any error of the Postgres client.
pub fn from_pg(e: &tokio_postgres::Error) -> Error {
    if let Some(db) = e.as_db_error() {
        // A refusal that comes with its own hint (an access rule, SPEC A.16) says best
        // what to do about it.
        if let (Some(ErrorCode::PermissionDenied), Some(hint)) =
            (code_for_sqlstate(db.code().code()), db.hint())
        {
            return Error::new(
                ErrorCode::PermissionDenied,
                format!("Permission denied: {}.", db.message()),
                hint,
            );
        }
        return from_sqlstate(db.code().code(), db.message());
    }
    // No SQLSTATE: the failure happened on the client side. Mistakes in our own
    // statements are bugs; everything else is the connection.
    let text = e.to_string();
    let ours = [
        "error serializing",
        "error deserializing",
        "invalid column",
        "invalid parameter",
    ];
    if ours.iter().any(|p| text.starts_with(p)) || text.contains("unexpected number of rows") {
        return internal(describe(e));
    }
    connection_failed(describe(e))
}

/// Maps a failure to get a connection from the pool.
pub fn from_pool(e: &deadpool_postgres::PoolError) -> Error {
    match e {
        deadpool_postgres::PoolError::Backend(pg) => from_pg(pg),
        other => connection_failed(other),
    }
}

/// The error with its causes, e.g. "error connecting to server: Connection refused".
fn describe(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlstate_mapping_table() {
        let cases = [
            ("42501", Some(ErrorCode::PermissionDenied)),
            ("55P03", Some(ErrorCode::RefConflict)),
            ("57014", Some(ErrorCode::RefConflict)),
            ("40P01", Some(ErrorCode::RefConflict)),
            ("22021", Some(ErrorCode::InvalidArgument)),
            ("22003", Some(ErrorCode::InvalidArgument)),
            ("3F000", Some(ErrorCode::NotInitialized)),
            ("42P01", Some(ErrorCode::NotInitialized)),
            ("08000", Some(ErrorCode::ConnectionFailed)),
            ("08006", Some(ErrorCode::ConnectionFailed)),
            ("08P01", Some(ErrorCode::ConnectionFailed)),
            ("28000", Some(ErrorCode::ConnectionFailed)),
            ("28P01", Some(ErrorCode::ConnectionFailed)),
            ("3D000", Some(ErrorCode::ConnectionFailed)),
            ("53300", Some(ErrorCode::ConnectionFailed)),
            ("26000", Some(ErrorCode::ConnectionFailed)),
            ("42P05", Some(ErrorCode::ConnectionFailed)),
            ("57P03", Some(ErrorCode::ConnectionFailed)),
            ("23505", None),
            ("40001", Some(ErrorCode::RefConflict)),
            ("XX000", None),
            ("", None),
        ];
        for (state, expected) in cases {
            assert_eq!(code_for_sqlstate(state), expected, "SQLSTATE {state}");
        }
    }

    #[test]
    fn errors_carry_the_hints_from_the_spec() {
        assert_eq!(
            not_initialized().hint,
            "Ask an admin to run `jennydb init`."
        );
        assert_eq!(
            connection_failed("refused").hint,
            "Check JENNYDB_URL and that the database is reachable."
        );
        assert_eq!(
            permission_denied("x").hint,
            "You can only write branches you own. Use jennydb_branch to get yours."
        );
        assert_eq!(
            schema_mismatch(9, 1, 2).hint,
            "Database is at version 9, this client supports 1\u{2013}2. Upgrade the client or run `jennydb init`."
        );
    }

    #[test]
    fn sqlstates_become_the_right_errors() {
        let e = from_sqlstate("42501", "permission denied for table refs");
        assert_eq!(e.code, ErrorCode::PermissionDenied);
        assert!(e.message.contains("permission denied for table refs"));
        assert_eq!(
            from_sqlstate("3F000", "schema \"jennydb\" does not exist").code,
            ErrorCode::NotInitialized
        );
        assert_eq!(
            from_sqlstate("28P01", "password authentication failed").code,
            ErrorCode::ConnectionFailed
        );
        let e = from_sqlstate(
            "08P01",
            "bind message supplies 1 parameters, but prepared statement \"s7\" requires 2",
        );
        assert!(e.hint.contains("max_prepared_statements"), "{}", e.hint);
        let e = from_sqlstate("XX000", "boom");
        assert_eq!(e.code, ErrorCode::Internal);
        assert!(e.message.contains("SQLSTATE XX000"));
    }

    #[test]
    fn internal_errors_have_distinct_reference_ids() {
        let (a, b) = (internal("x"), internal("x"));
        assert!(a.hint.starts_with("Unexpected error (ref "));
        assert!(a.hint.ends_with("). Report it; retrying may not help."));
        assert_ne!(a.hint, b.hint);
    }
}
