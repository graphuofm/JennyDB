//! Text normalization and the validation rules for the text fields of objects
//! (SPEC 4.2 rule 4, 4.5, 4.6).

use std::borrow::Cow;

use unicode_normalization::{UnicodeNormalization, is_nfc};

use crate::error::Error;

pub const MAX_KIND_CHARS: usize = 64;
pub const MAX_PATH_BYTES: usize = 512;
pub const MAX_AUTHOR_CHARS: usize = 128;
pub const MAX_MESSAGE_CHARS: usize = 4096;
pub const MAX_IDEMPOTENCY_KEY_CHARS: usize = 128;
/// SPEC-GAP: the spec gives no length limit for `content_type`; 255 bytes is generous
/// for any MIME type with parameters.
pub const MAX_CONTENT_TYPE_BYTES: usize = 255;

/// The Unicode version whose NFC rules are part of the format.
///
/// SPEC-GAP: the spec says "NFC" without a Unicode version. Normalization of code points
/// that are unassigned today can change when a later Unicode version assigns them, which
/// would give the same text a different id. So the tables are frozen: the
/// `unicode-normalization` crate is pinned to an exact version, and code points not
/// assigned in this Unicode version are left as they are.
pub const UNICODE_VERSION: (u8, u8, u8) = (18, 0, 0);

/// Normalizes to Unicode NFC. Borrows when the input is already normalized.
pub fn nfc(s: &str) -> Cow<'_, str> {
    if is_nfc(s) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.nfc().collect())
    }
}

/// `kind`: 1–64 characters from `[a-z0-9_.-]`.
pub fn validate_kind(kind: &str) -> Result<(), Error> {
    let ok_len = (1..=MAX_KIND_CHARS).contains(&kind.len());
    let ok_chars = kind
        .bytes()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-'));
    if ok_len && ok_chars {
        Ok(())
    } else {
        Err(Error::invalid_argument(
            "kind",
            "must be 1-64 characters from [a-z0-9_.-]",
        ))
    }
}

/// `content_type`: NFC, 1–255 bytes, no control characters.
pub fn canonical_content_type(content_type: &str) -> Result<String, Error> {
    let ct = nfc(content_type);
    if ct.is_empty() || ct.len() > MAX_CONTENT_TYPE_BYTES || ct.chars().any(char::is_control) {
        return Err(Error::invalid_argument(
            "content_type",
            "must be a MIME type of 1-255 bytes without control characters",
        ));
    }
    Ok(ct.into_owned())
}

/// A named-entry path: NFC, 1–512 bytes, `/`-separated segments, no empty segment,
/// no leading or trailing `/`, no control characters.
pub fn canonical_path(path: &str) -> Result<String, Error> {
    let p = nfc(path);
    if p.is_empty() {
        return Err(Error::invalid_path(path, "path is empty"));
    }
    if p.len() > MAX_PATH_BYTES {
        return Err(Error::invalid_path(path, "path is longer than 512 bytes"));
    }
    if p.chars().any(char::is_control) {
        return Err(Error::invalid_path(
            path,
            "path contains a control character",
        ));
    }
    if p.starts_with('/') || p.ends_with('/') {
        return Err(Error::invalid_path(path, "path starts or ends with '/'"));
    }
    if p.contains("//") {
        return Err(Error::invalid_path(path, "path has an empty segment"));
    }
    Ok(p.into_owned())
}

/// Whether a content type means JSON for the purpose of structural splitting (SPEC 4.4):
/// its essence, the part before any `;` parameters, is `application/json`, compared
/// without regard to ASCII case. So `application/json; charset=utf-8` qualifies, and
/// `application/ld+json` or `text/json` do not.
pub fn is_json_content_type(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or("");
    essence
        .trim_matches([' ', '\t'])
        .eq_ignore_ascii_case("application/json")
}

/// NFC-normalizes `value` and checks that it has between `min` and `max` characters.
///
/// SPEC-GAP: U+0000 is rejected in every text field. Postgres `text` and `jsonb` cannot
/// store it, so an object containing it could never be written to the query tables.
pub fn canonical_text(field: &str, value: &str, min: usize, max: usize) -> Result<String, Error> {
    if value.contains('\0') {
        return Err(Error::invalid_argument(
            field,
            "must not contain the character U+0000",
        ));
    }
    let v = nfc(value);
    let chars = v.chars().count();
    if chars < min || chars > max {
        return Err(Error::invalid_argument(
            field,
            format!("must be {min}-{max} characters"),
        ));
    }
    Ok(v.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn nfc_composes() {
        assert_eq!(nfc("e\u{301}"), "\u{e9}");
        assert!(matches!(nfc("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn kind_rules() {
        for ok in ["a", "lemma", "tool_call.v2-x", &"k".repeat(64)] {
            assert!(validate_kind(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Lemma", "a b", "引理", &"k".repeat(65), "a/b"] {
            assert_eq!(
                validate_kind(bad).unwrap_err().code,
                ErrorCode::InvalidArgument,
                "{bad}"
            );
        }
    }

    #[test]
    fn path_rules() {
        assert_eq!(canonical_path("plan/current").unwrap(), "plan/current");
        assert_eq!(
            canonical_path("plan/cafe\u{301}").unwrap(),
            "plan/caf\u{e9}"
        );
        assert_eq!(canonical_path(&"a".repeat(512)).unwrap().len(), 512);
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            "/",
            "a\nb",
            "a\u{7f}",
            &"a".repeat(513),
        ] {
            assert_eq!(
                canonical_path(bad).unwrap_err().code,
                ErrorCode::InvalidPath,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn path_length_is_measured_after_normalization() {
        // 256 decomposed "é" are 768 bytes before NFC and 512 bytes after.
        assert!(canonical_path(&"e\u{301}".repeat(256)).is_ok());
        assert!(canonical_path(&"e\u{301}".repeat(257)).is_err());
    }

    #[test]
    fn the_nfc_tables_are_the_frozen_unicode_version() {
        // If this fails, the unicode-normalization pin moved: that is a format change.
        assert_eq!(unicode_normalization::UNICODE_VERSION, UNICODE_VERSION);
    }

    #[test]
    fn json_content_types() {
        for yes in [
            "application/json",
            "Application/JSON",
            "application/json; charset=utf-8",
            "application/json;charset=UTF-8",
            " application/json ; x=y",
        ] {
            assert!(is_json_content_type(yes), "{yes}");
        }
        for no in [
            "application/ld+json",
            "text/json",
            "application/jsonl",
            "application/json5",
            "json",
            "",
            "text/plain; application/json",
        ] {
            assert!(!is_json_content_type(no), "{no}");
        }
    }

    #[test]
    fn nul_is_rejected_in_text() {
        assert_eq!(
            canonical_text("author", "a\0b", 1, 128).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            canonical_path("a/\0").unwrap_err().code,
            ErrorCode::InvalidPath
        );
        assert!(canonical_content_type("text/\0plain").is_err());
        // Other control characters are fine in free text such as commit messages.
        assert_eq!(
            canonical_text("message", "line 1\nline 2\ttabbed", 0, 4096).unwrap(),
            "line 1\nline 2\ttabbed"
        );
    }

    #[test]
    fn text_length_counts_characters() {
        assert!(canonical_text("author", &"名".repeat(128), 1, 128).is_ok());
        assert!(canonical_text("author", &"名".repeat(129), 1, 128).is_err());
        assert!(canonical_text("author", "", 1, 128).is_err());
    }
}
