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

/// NFC-normalizes `value` and checks that it has between `min` and `max` characters.
pub fn canonical_text(field: &str, value: &str, min: usize, max: usize) -> Result<String, Error> {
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
    fn text_length_counts_characters() {
        assert!(canonical_text("author", &"名".repeat(128), 1, 128).is_ok());
        assert!(canonical_text("author", &"名".repeat(129), 1, 128).is_err());
        assert!(canonical_text("author", "", 1, 128).is_err());
    }
}
