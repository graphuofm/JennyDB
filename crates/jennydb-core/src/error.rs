//! Error codes shared by every JennyDB interface (SPEC section 10).

use std::fmt;

use crate::id::ObjectId;

/// The complete list of user-facing error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    NotInitialized,
    ConnectionFailed,
    SchemaMismatch,
    PermissionDenied,
    RefProtected,
    RefNotFound,
    RefExists,
    RefConflict,
    NodeNotFound,
    CommitNotFound,
    AmbiguousId,
    InvalidArgument,
    InvalidAttrs,
    InvalidPath,
    PayloadTooLarge,
    LeaseHeld,
    VersionMismatch,
    GateRejected,
    MergeFailed,
    CorruptObject,
    Internal,
}

impl ErrorCode {
    pub const ALL: [ErrorCode; 21] = [
        ErrorCode::NotInitialized,
        ErrorCode::ConnectionFailed,
        ErrorCode::SchemaMismatch,
        ErrorCode::PermissionDenied,
        ErrorCode::RefProtected,
        ErrorCode::RefNotFound,
        ErrorCode::RefExists,
        ErrorCode::RefConflict,
        ErrorCode::NodeNotFound,
        ErrorCode::CommitNotFound,
        ErrorCode::AmbiguousId,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidAttrs,
        ErrorCode::InvalidPath,
        ErrorCode::PayloadTooLarge,
        ErrorCode::LeaseHeld,
        ErrorCode::VersionMismatch,
        ErrorCode::GateRejected,
        ErrorCode::MergeFailed,
        ErrorCode::CorruptObject,
        ErrorCode::Internal,
    ];

    /// The wire name, e.g. `REF_CONFLICT`.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::NotInitialized => "NOT_INITIALIZED",
            ErrorCode::ConnectionFailed => "CONNECTION_FAILED",
            ErrorCode::SchemaMismatch => "SCHEMA_MISMATCH",
            ErrorCode::PermissionDenied => "PERMISSION_DENIED",
            ErrorCode::RefProtected => "REF_PROTECTED",
            ErrorCode::RefNotFound => "REF_NOT_FOUND",
            ErrorCode::RefExists => "REF_EXISTS",
            ErrorCode::RefConflict => "REF_CONFLICT",
            ErrorCode::NodeNotFound => "NODE_NOT_FOUND",
            ErrorCode::CommitNotFound => "COMMIT_NOT_FOUND",
            ErrorCode::AmbiguousId => "AMBIGUOUS_ID",
            ErrorCode::InvalidArgument => "INVALID_ARGUMENT",
            ErrorCode::InvalidAttrs => "INVALID_ATTRS",
            ErrorCode::InvalidPath => "INVALID_PATH",
            ErrorCode::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            ErrorCode::LeaseHeld => "LEASE_HELD",
            ErrorCode::VersionMismatch => "VERSION_MISMATCH",
            ErrorCode::GateRejected => "GATE_REJECTED",
            ErrorCode::MergeFailed => "MERGE_FAILED",
            ErrorCode::CorruptObject => "CORRUPT_OBJECT",
            ErrorCode::Internal => "INTERNAL",
        }
    }

    /// The command line exit code for this error (SPEC 8.3 and section 10).
    pub fn exit_code(self) -> i32 {
        match self {
            ErrorCode::NotInitialized | ErrorCode::ConnectionFailed | ErrorCode::SchemaMismatch => {
                6
            }
            ErrorCode::PermissionDenied | ErrorCode::RefProtected => 5,
            ErrorCode::RefNotFound | ErrorCode::NodeNotFound | ErrorCode::CommitNotFound => 4,
            ErrorCode::RefExists
            | ErrorCode::RefConflict
            | ErrorCode::LeaseHeld
            | ErrorCode::VersionMismatch => 3,
            ErrorCode::AmbiguousId
            | ErrorCode::InvalidArgument
            | ErrorCode::InvalidAttrs
            | ErrorCode::InvalidPath
            | ErrorCode::PayloadTooLarge => 2,
            ErrorCode::GateRejected
            | ErrorCode::MergeFailed
            | ErrorCode::CorruptObject
            | ErrorCode::Internal => 1,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A user-facing error: a code, a message, and a hint that tells an agent what to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    pub hint: String,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Error {
            code,
            message: message.into(),
            hint: hint.into(),
        }
    }

    /// `INVALID_ARGUMENT` with the hint template `Field <field>: <reason>.`
    pub fn invalid_argument(field: &str, reason: impl fmt::Display) -> Self {
        Error::new(
            ErrorCode::InvalidArgument,
            format!("Invalid argument '{field}': {reason}."),
            format!("Field {field}: {reason}."),
        )
    }

    /// `INVALID_ATTRS` with the fixed hint from section 10.
    pub fn invalid_attrs(reason: impl fmt::Display) -> Self {
        Error::new(
            ErrorCode::InvalidAttrs,
            format!("Invalid attrs: {reason}."),
            "Store large or exact numbers as strings; keep attrs under 64 KiB.",
        )
    }

    /// `INVALID_PATH` with the fixed hint from section 10.
    pub fn invalid_path(path: &str, reason: impl fmt::Display) -> Self {
        // Control characters must not leak into the message.
        let shown: String = path
            .chars()
            .take(80)
            .map(|c| if c.is_control() { '?' } else { c })
            .collect();
        Error::new(
            ErrorCode::InvalidPath,
            format!("Invalid path '{shown}': {reason}."),
            "Use segments like 'plan/current', no leading or trailing '/'.",
        )
    }

    /// `CORRUPT_OBJECT` for the object `id`.
    pub fn corrupt(id: &ObjectId, detail: impl fmt::Display) -> Self {
        Error::new(
            ErrorCode::CorruptObject,
            format!("Object {id} failed validation: {detail}."),
            format!("Data integrity problem on {id}. Report this to an admin; do not retry."),
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} {}", self.code, self.message, self.hint)
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_screaming_snake() {
        let mut seen = std::collections::HashSet::new();
        for code in ErrorCode::ALL {
            let s = code.as_str();
            assert!(seen.insert(s), "duplicate code {s}");
            assert!(s.chars().all(|c| c.is_ascii_uppercase() || c == '_'));
            assert!((1..=6).contains(&code.exit_code()));
        }
        assert_eq!(seen.len(), 21);
    }

    #[test]
    fn exit_codes_match_spec_table() {
        assert_eq!(ErrorCode::NotInitialized.exit_code(), 6);
        assert_eq!(ErrorCode::PermissionDenied.exit_code(), 5);
        assert_eq!(ErrorCode::RefNotFound.exit_code(), 4);
        assert_eq!(ErrorCode::RefExists.exit_code(), 3);
        assert_eq!(ErrorCode::LeaseHeld.exit_code(), 3);
        assert_eq!(ErrorCode::AmbiguousId.exit_code(), 2);
        assert_eq!(ErrorCode::PayloadTooLarge.exit_code(), 2);
        assert_eq!(ErrorCode::GateRejected.exit_code(), 1);
        assert_eq!(ErrorCode::CorruptObject.exit_code(), 1);
    }

    #[test]
    fn hints_follow_the_templates() {
        let e = Error::invalid_argument("kind", "must be 1-64 characters");
        assert_eq!(e.hint, "Field kind: must be 1-64 characters.");
        let id = ObjectId::from_bytes([0xab; 32]);
        let e = Error::corrupt(&id, "hash mismatch");
        assert!(
            e.hint
                .starts_with(&format!("Data integrity problem on {id}."))
        );
    }
}
