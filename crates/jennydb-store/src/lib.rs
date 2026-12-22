//! JennyDB Postgres layer (SPEC sections 5 and 6).
//!
//! Everything here talks to the user's own Postgres and nothing else. The SQL is
//! standard SQL and PL/pgSQL: no extensions, no superuser, runs on Amazon RDS.
//!
//! - [`Store::connect`]: connection pool, TLS (`sslmode`, `sslrootcert`)
//! - [`Store::init`]: migrations, root commit, protected `main` (SPEC 5.3)
//! - [`Store::doctor`]: health checks with concrete fixes
//! - [`Store::write_nodes`], [`Store::read_node`], [`Store::read_node_content`]: the
//!   write path and verified reads (SPEC 6.1)
//! - [`branch`]: branches and commits (SPEC 6.2)
//! - [`access`]: access rules and principals (SPEC A.16)
//! - [`coord`]: task leases and the shared key-value store (SPEC 6.7)
//! - [`Store::gc`]: garbage collection (SPEC 6.8)
//! - [`error`]: Postgres error codes mapped to the codes of SPEC section 10

pub mod access;
pub mod branch;
mod conn;
pub mod coord;
mod doctor;
pub mod error;
mod gc;
mod migrate;
mod query;
#[cfg(feature = "testing")]
pub mod testing;
mod write;

pub use access::{AccessRule, Allowed, Principal};
pub use branch::{CommitInfo, CommitRequest, Identity, Page, RefInfo};
pub use conn::{PASSWORD_COMMAND_VAR, PasswordCommand, Store, TlsMode};
pub use coord::Lease;
pub use doctor::{AuditVerification, Check, CheckStatus, DoctorReport};
pub use gc::{GcReport, WRITER_GUARD};
pub use jennydb_core as core;
pub use migrate::{
    InitOptions, InitReport, MIGRATIONS, Migration, REQUIRED_VERSION_MAX, ROLES_MIGRATION,
    SCHEMA_VERSION_MAX, SCHEMA_VERSION_MIN, SchemaStatus,
};
pub use query::{
    Attestation, Diff, Impact, ImpactItem, Listing, NodeFilter, NodeInfo, Standing, Stats,
};
pub use write::WriteReport;

/// The result type of every store operation: errors carry a code, a message and a hint.
pub type Result<T> = std::result::Result<T, jennydb_core::Error>;
