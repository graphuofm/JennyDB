//! Node bodies (SPEC 4.5).
//!
//! | key | field            | type          |
//! |-----|------------------|---------------|
//! | 0   | kind             | text          |
//! | 1   | payload          | content ref   |
//! | 2   | content_type     | text          |
//! | 3   | payload_encoding | uint          |
//! | 4   | attrs            | text (JCS)    |
//! | 5   | derived_from     | [bytes(32)]   |
//! | 6   | canonical_key    | bytes(32)     |
//!
//! Author, model and time are deliberately absent, so the same content produced by two
//! agents is the same Node.

use crate::cbor::{self, CborError, Fields, Value};
use crate::content::ContentRef;
use crate::error::Error;
use crate::id::{ObjectId, ObjectType, object_id};
use crate::json::{self, Json};
use crate::text;

pub const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";
pub const JSON_CONTENT_TYPE: &str = "application/json";
/// Largest serialized attrs, in bytes (64 KiB).
pub const MAX_ATTRS_BYTES: usize = 65536;
/// SPEC-GAP: the spec sets no limit on `derived_from`. The `node_parents.ord` column is
/// a smallint, so 32767 is the most the schema can hold.
pub const MAX_DERIVED_FROM: usize = 32767;

/// How the payload content is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadEncoding {
    /// The content is the caller's bytes. Encoded by leaving key 3 out.
    Raw = 0,
    /// The content is JCS JSON with long strings moved out (SPEC 4.4).
    JsonSplit = 1,
}

/// A Node's content: keys 1 to 3 of the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    pub content: ContentRef,
    /// `None` means `application/octet-stream`.
    pub content_type: Option<String>,
    pub encoding: PayloadEncoding,
}

impl Payload {
    /// The content type, with the default filled in.
    pub fn content_type(&self) -> &str {
        self.content_type.as_deref().unwrap_or(DEFAULT_CONTENT_TYPE)
    }
}

/// A Node: one unit of work product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub kind: String,
    pub payload: Option<Payload>,
    /// A JSON object as text. Any JSON object is accepted on input; the canonical form
    /// is its JCS serialization, and `None` when the object is empty.
    pub attrs: Option<String>,
    /// Derivation sources, in their final order. Sorting and de-duplicating (the SDK
    /// default) happens in [`crate::prepare::prepare_node`], because the body does not
    /// record whether the order is meaningful.
    pub derived_from: Vec<ObjectId>,
    pub canonical_key: Option<ObjectId>,
}

/// Canonicalizes attrs: a JSON object, strings normalized to NFC, serialized with JCS.
/// Returns `None` for the empty object.
///
/// SPEC-GAP: rule 4.2.4 (all text is NFC) is applied to the strings and keys inside the
/// JSON, before JCS. Normalizing the serialized text as a whole could corrupt it, since
/// an escape like `\n` followed by a combining mark would compose into another letter.
pub fn canonical_attrs(attrs: &str) -> Result<Option<String>, Error> {
    let parsed = json::parse(attrs.as_bytes()).map_err(Error::invalid_attrs)?;
    let Json::Object(_) = parsed else {
        return Err(Error::invalid_attrs("attrs must be a JSON object"));
    };
    // SPEC-GAP: U+0000 cannot be stored in Postgres jsonb, where attrs are projected.
    if parsed.contains_nul() {
        return Err(Error::invalid_attrs(
            "attrs must not contain the character U+0000",
        ));
    }
    let normalized = parsed.into_nfc().map_err(Error::invalid_attrs)?;
    if normalized == Json::Object(Vec::new()) {
        return Ok(None);
    }
    let jcs = normalized.to_jcs();
    if jcs.len() > MAX_ATTRS_BYTES {
        return Err(Error::invalid_attrs("attrs are larger than 64 KiB"));
    }
    Ok(Some(String::from_utf8(jcs).expect("JCS output is UTF-8")))
}

impl Node {
    /// Validates the Node and brings every field into its canonical form.
    pub fn canonical(mut self) -> Result<Node, Error> {
        text::validate_kind(&self.kind)?;
        if let Some(payload) = &mut self.payload {
            if let Some(ct) = &payload.content_type {
                let ct = text::canonical_content_type(ct)?;
                // SPEC-GAP: an explicit default content type is encoded like an absent
                // one, so both spellings of the same Node share an id.
                payload.content_type = (ct != DEFAULT_CONTENT_TYPE).then_some(ct);
            }
            if payload.encoding == PayloadEncoding::JsonSplit
                && !payload
                    .content_type
                    .as_deref()
                    .is_some_and(text::is_json_content_type)
            {
                return Err(Error::invalid_argument(
                    "payload_encoding",
                    "JSON splitting requires a content_type of application/json",
                ));
            }
        }
        if let Some(attrs) = &self.attrs {
            self.attrs = canonical_attrs(attrs)?;
        }
        if self.derived_from.len() > MAX_DERIVED_FROM {
            return Err(Error::invalid_argument(
                "derived_from",
                format!("at most {MAX_DERIVED_FROM} entries"),
            ));
        }
        Ok(self)
    }

    /// Encodes the Node body (canonical CBOR).
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let node = self.clone().canonical()?;
        let mut map = vec![(0, Value::Text(node.kind))];
        if let Some(payload) = node.payload {
            map.push((1, payload.content.to_value()));
            if let Some(ct) = payload.content_type {
                map.push((2, Value::Text(ct)));
            }
            if payload.encoding == PayloadEncoding::JsonSplit {
                map.push((3, Value::Uint(1)));
            }
        }
        if let Some(attrs) = node.attrs {
            map.push((4, Value::Text(attrs)));
        }
        if !node.derived_from.is_empty() {
            map.push((5, Value::ids(&node.derived_from)));
        }
        if let Some(key) = node.canonical_key {
            map.push((6, Value::id(&key)));
        }
        Ok(cbor::encode_map(&map))
    }

    /// The Node's id.
    pub fn id(&self) -> Result<ObjectId, Error> {
        Ok(object_id(ObjectType::Node, &self.encode()?))
    }

    /// Decodes a Node body. Anything that is not exactly what [`Node::encode`] would
    /// produce is rejected with `CORRUPT_OBJECT`.
    pub fn decode(body: &[u8]) -> Result<Node, Error> {
        let corrupt = |detail: String| Error::corrupt(&object_id(ObjectType::Node, body), detail);
        let node = Self::parse(body).map_err(|e| corrupt(e.0))?;
        match node.encode() {
            Ok(again) if again == body => Ok(node),
            Ok(_) => Err(corrupt("not the canonical encoding".to_owned())),
            Err(e) => Err(corrupt(e.message)),
        }
    }

    fn parse(body: &[u8]) -> Result<Node, CborError> {
        let mut f = Fields::new(cbor::decode_map(body)?);
        let kind = f.require(0, "kind")?.into_text("kind")?;
        let content = f
            .take(1)
            .map(|v| ContentRef::from_value(v, "payload"))
            .transpose()?;
        let content_type = f.take(2).map(|v| v.into_text("content_type")).transpose()?;
        let encoding = match f
            .take(3)
            .map(|v| v.into_uint("payload_encoding"))
            .transpose()?
        {
            None | Some(0) => PayloadEncoding::Raw,
            Some(1) => PayloadEncoding::JsonSplit,
            Some(other) => return Err(CborError(format!("unknown payload_encoding {other}"))),
        };
        let payload = match content {
            Some(content) => Some(Payload {
                content,
                content_type,
                encoding,
            }),
            None if content_type.is_some() || encoding != PayloadEncoding::Raw => {
                return Err(CborError(
                    "content_type or payload_encoding without a payload".into(),
                ));
            }
            None => None,
        };
        let attrs = f.take(4).map(|v| v.into_text("attrs")).transpose()?;
        let derived_from = f
            .take(5)
            .map(|v| v.into_ids("derived_from"))
            .transpose()?
            .unwrap_or_default();
        let canonical_key = f.take(6).map(|v| v.into_id("canonical_key")).transpose()?;
        f.finish()?;
        Ok(Node {
            kind,
            payload,
            attrs,
            derived_from,
            canonical_key,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::ContentTag;
    use crate::error::ErrorCode;

    fn id(n: u8) -> ObjectId {
        ObjectId::from_bytes([n; 32])
    }

    fn minimal() -> Node {
        Node {
            kind: "note".into(),
            payload: None,
            attrs: None,
            derived_from: vec![],
            canonical_key: None,
        }
    }

    fn full() -> Node {
        Node {
            kind: "lemma".into(),
            payload: Some(Payload {
                content: ContentRef {
                    tag: ContentTag::Blob,
                    id: id(1),
                },
                content_type: Some("application/json".into()),
                encoding: PayloadEncoding::JsonSplit,
            }),
            attrs: Some(r#"{"verified":true,"n":1}"#.into()),
            derived_from: vec![id(3), id(2)],
            canonical_key: Some(id(4)),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        crate::id::to_hex(bytes)
    }

    #[test]
    fn minimal_node_bytes() {
        // {0: "note"}
        assert_eq!(hex(&minimal().encode().unwrap()), "a100646e6f7465");
    }

    #[test]
    fn full_node_bytes() {
        let expected = [
            "a7",
            "00",
            "656c656d6d61",
            "01",
            "82",
            "02",
            "5820",
            &"01".repeat(32),
            "02",
            "70",
            &hex(b"application/json"),
            "03",
            "01",
            "04",
            "77",
            &hex(br#"{"n":1,"verified":true}"#),
            "05",
            "82",
            "5820",
            &"03".repeat(32),
            "5820",
            &"02".repeat(32),
            "06",
            "5820",
            &"04".repeat(32),
        ]
        .concat();
        assert_eq!(hex(&full().encode().unwrap()), expected);
    }

    #[test]
    fn round_trip() {
        for node in [minimal(), full()] {
            let body = node.encode().unwrap();
            let back = Node::decode(&body).unwrap();
            assert_eq!(back, node.clone().canonical().unwrap());
            assert_eq!(back.encode().unwrap(), body);
        }
    }

    #[test]
    fn derived_from_order_is_kept() {
        let mut a = full();
        let mut b = full();
        a.derived_from = vec![id(2), id(3)];
        b.derived_from = vec![id(3), id(2)];
        assert_ne!(a.id().unwrap(), b.id().unwrap());
        assert_eq!(
            Node::decode(&b.encode().unwrap()).unwrap().derived_from,
            vec![id(3), id(2)]
        );
    }

    #[test]
    fn default_content_type_is_left_out() {
        let with = |ct: Option<&str>| Node {
            payload: Some(Payload {
                content: ContentRef {
                    tag: ContentTag::Chunk,
                    id: id(1),
                },
                content_type: ct.map(str::to_owned),
                encoding: PayloadEncoding::Raw,
            }),
            ..minimal()
        };
        assert_eq!(
            with(Some(DEFAULT_CONTENT_TYPE)).id().unwrap(),
            with(None).id().unwrap()
        );
        assert_ne!(
            with(Some("text/plain")).id().unwrap(),
            with(None).id().unwrap()
        );
        assert_eq!(
            with(None)
                .canonical()
                .unwrap()
                .payload
                .unwrap()
                .content_type(),
            DEFAULT_CONTENT_TYPE
        );
    }

    #[test]
    fn attrs_are_canonicalized() {
        let with = |attrs: &str| Node {
            attrs: Some(attrs.into()),
            ..minimal()
        };
        let a = with(r#"{ "b": 1.0, "a": "x" }"#);
        let b = with(r#"{"a":"x","b":1}"#);
        assert_eq!(a.id().unwrap(), b.id().unwrap());
        assert_eq!(
            a.canonical().unwrap().attrs.as_deref(),
            Some(r#"{"a":"x","b":1}"#)
        );
        // The empty object is the same as no attrs.
        assert_eq!(with("{}").id().unwrap(), minimal().id().unwrap());
        assert_eq!(with(" { } ").canonical().unwrap().attrs, None);
    }

    #[test]
    fn attrs_strings_are_nfc_normalized() {
        let decomposed = Node {
            attrs: Some("{\"cafe\u{301}\":\"e\u{301}\"}".into()),
            ..minimal()
        };
        let composed = Node {
            attrs: Some("{\"caf\u{e9}\":\"\u{e9}\"}".into()),
            ..minimal()
        };
        assert_eq!(decomposed.id().unwrap(), composed.id().unwrap());
        assert_eq!(decomposed.encode().unwrap(), composed.encode().unwrap());
    }

    #[test]
    fn invalid_attrs() {
        let big = format!(r#"{{"k":"{}"}}"#, "v".repeat(MAX_ATTRS_BYTES));
        for attrs in [
            "[]",
            "1",
            "\"x\"",
            "null",
            "{",
            r#"{"a":1,"a":2}"#,
            r#"{"n":12345678901234567890}"#,
            r#"{"n":0.1000000000000000055}"#,
            r#"{"n":1e999}"#,
            "{\"e\u{301}\":1,\"\u{e9}\":2}",
            &big,
        ] {
            let node = Node {
                attrs: Some(attrs.into()),
                ..minimal()
            };
            let e = node.encode().unwrap_err();
            assert_eq!(
                e.code,
                ErrorCode::InvalidAttrs,
                "{}",
                &attrs[..attrs.len().min(40)]
            );
            assert_eq!(
                e.hint,
                "Store large or exact numbers as strings; keep attrs under 64 KiB."
            );
        }
        // Exactly at the limit is fine: {"k":"vvv…"} with 65536 bytes in total.
        let at_limit = format!(r#"{{"k":"{}"}}"#, "v".repeat(MAX_ATTRS_BYTES - 8));
        assert_eq!(at_limit.len(), MAX_ATTRS_BYTES);
        assert!(
            Node {
                attrs: Some(at_limit),
                ..minimal()
            }
            .encode()
            .is_ok()
        );
    }

    #[test]
    fn nul_is_rejected_in_attrs() {
        for attrs in [
            "{\"a\":\"x\\u0000y\"}",
            "{\"k\\u0000\":1}",
            "{\"a\":[{\"b\":\"\\u0000\"}]}",
        ] {
            let node = Node {
                attrs: Some(attrs.into()),
                ..minimal()
            };
            assert_eq!(
                node.encode().unwrap_err().code,
                ErrorCode::InvalidAttrs,
                "{attrs}"
            );
        }
        // A body that carries such attrs is not a valid Node.
        let body = cbor::encode_map(&[
            (0, Value::Text("k".into())),
            (4, Value::Text("{\"a\":\"\\u0000\"}".into())),
        ]);
        assert_eq!(
            Node::decode(&body).unwrap_err().code,
            ErrorCode::CorruptObject
        );
    }

    #[test]
    fn split_encoding_accepts_json_content_types_with_parameters() {
        let with = |ct: &str| Node {
            payload: Some(Payload {
                content: ContentRef {
                    tag: ContentTag::Chunk,
                    id: id(1),
                },
                content_type: Some(ct.into()),
                encoding: PayloadEncoding::JsonSplit,
            }),
            ..minimal()
        };
        for ct in [
            "application/json",
            "application/json; charset=utf-8",
            "Application/JSON",
        ] {
            let node = with(ct);
            let back = Node::decode(&node.encode().unwrap()).unwrap();
            assert_eq!(
                back.payload.unwrap().content_type.as_deref(),
                Some(ct),
                "kept as written"
            );
        }
        assert!(with("application/ld+json").encode().is_err());
    }

    #[test]
    fn invalid_fields() {
        let bad_kind = Node {
            kind: "Bad Kind".into(),
            ..minimal()
        };
        assert_eq!(
            bad_kind.encode().unwrap_err().code,
            ErrorCode::InvalidArgument
        );

        let mut split_without_json = full();
        split_without_json.payload.as_mut().unwrap().content_type = Some("text/plain".into());
        assert_eq!(
            split_without_json.encode().unwrap_err().code,
            ErrorCode::InvalidArgument
        );

        let mut bad_ct = full();
        bad_ct.payload.as_mut().unwrap().content_type = Some("".into());
        assert_eq!(
            bad_ct.encode().unwrap_err().code,
            ErrorCode::InvalidArgument
        );

        let too_many = Node {
            derived_from: vec![id(1); MAX_DERIVED_FROM + 1],
            ..minimal()
        };
        assert_eq!(
            too_many.encode().unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn decode_rejects_non_canonical_bodies() {
        let text = |s: &str| Value::Text(s.into());
        let chunk_ref = || {
            ContentRef {
                tag: ContentTag::Chunk,
                id: id(1),
            }
            .to_value()
        };
        let cases: Vec<(&str, Vec<(u64, Value)>)> = vec![
            ("missing kind", vec![(4, text(r#"{"a":1}"#))]),
            ("invalid kind", vec![(0, text("Bad"))]),
            ("kind of wrong type", vec![(0, Value::Uint(1))]),
            (
                "explicit encoding 0",
                vec![(0, text("k")), (1, chunk_ref()), (3, Value::Uint(0))],
            ),
            (
                "unknown encoding",
                vec![(0, text("k")), (1, chunk_ref()), (3, Value::Uint(2))],
            ),
            (
                "content_type without payload",
                vec![(0, text("k")), (2, text("text/plain"))],
            ),
            (
                "encoding without payload",
                vec![(0, text("k")), (3, Value::Uint(1))],
            ),
            (
                "explicit default content type",
                vec![
                    (0, text("k")),
                    (1, chunk_ref()),
                    (2, text(DEFAULT_CONTENT_TYPE)),
                ],
            ),
            (
                "split without json content type",
                vec![(0, text("k")), (1, chunk_ref()), (3, Value::Uint(1))],
            ),
            ("empty attrs object", vec![(0, text("k")), (4, text("{}"))]),
            (
                "attrs not in JCS form",
                vec![(0, text("k")), (4, text(r#"{"b":1,"a":2}"#))],
            ),
            (
                "attrs with whitespace",
                vec![(0, text("k")), (4, text(r#"{"a": 1}"#))],
            ),
            (
                "attrs not an object",
                vec![(0, text("k")), (4, text("[1]"))],
            ),
            (
                "attrs not NFC",
                vec![(0, text("k")), (4, text("{\"a\":\"e\u{301}\"}"))],
            ),
            (
                "empty derived_from",
                vec![(0, text("k")), (5, Value::Array(vec![]))],
            ),
            (
                "derived_from id too short",
                vec![
                    (0, text("k")),
                    (5, Value::Array(vec![Value::Bytes(vec![1; 31])])),
                ],
            ),
            (
                "canonical_key too long",
                vec![(0, text("k")), (6, Value::Bytes(vec![1; 33]))],
            ),
            ("null field", vec![(0, text("k")), (4, Value::Null)]),
            ("unknown field", vec![(0, text("k")), (7, Value::Uint(1))]),
            (
                "payload with unknown tag",
                vec![
                    (0, text("k")),
                    (1, Value::Array(vec![Value::Uint(3), Value::id(&id(1))])),
                ],
            ),
            (
                "payload with three items",
                vec![
                    (0, text("k")),
                    (
                        1,
                        Value::Array(vec![Value::Uint(1), Value::id(&id(1)), Value::Uint(0)]),
                    ),
                ],
            ),
        ];
        for (name, map) in cases {
            let body = cbor::encode_map(&map);
            let e = Node::decode(&body).expect_err(name);
            assert_eq!(e.code, ErrorCode::CorruptObject, "{name}");
            assert!(
                e.hint
                    .contains(&object_id(ObjectType::Node, &body).to_hex()),
                "{name}"
            );
        }
        assert_eq!(
            Node::decode(b"").unwrap_err().code,
            ErrorCode::CorruptObject
        );
        assert_eq!(
            Node::decode(&[0xff; 10]).unwrap_err().code,
            ErrorCode::CorruptObject
        );
    }
}
