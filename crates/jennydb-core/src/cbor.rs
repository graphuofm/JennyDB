//! Canonical CBOR (SPEC 4.2).
//!
//! The format uses a tiny subset of CBOR: a top-level map with unsigned integer keys in
//! ascending order, whose values are unsigned integers, byte strings, text strings,
//! arrays of those, and (only for path deletion) null.
//!
//! The encoder is written by hand so the bytes never depend on a library's defaults.
//! The decoder parses with `ciborium`, converts to the restricted [`Value`] model,
//! re-encodes, and rejects the input unless the bytes match exactly. That single check
//! covers non-shortest integers, indefinite lengths, unsorted or duplicate keys and
//! trailing bytes; tags, floats, negative integers, booleans and nested maps are rejected
//! during conversion.
//!
//! NFC normalization of text is the job of the object layer ([`crate::node`],
//! [`crate::commit`]), which normalizes before encoding and re-encodes when decoding.

use std::fmt;

use crate::id::ObjectId;

/// A value inside an object body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Uint(u64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    Null,
}

/// An object body: `(key, value)` pairs with strictly ascending keys.
pub type Map = Vec<(u64, Value)>;

/// Why a byte string is not a canonical body. Callers turn this into `CORRUPT_OBJECT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CborError(pub String);

impl fmt::Display for CborError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn err<T>(msg: impl Into<String>) -> Result<T, CborError> {
    Err(CborError(msg.into()))
}

/// Encodes a body. Keys must be strictly ascending.
///
/// # Panics
/// Panics if the keys are not strictly ascending; that is a bug in the caller, never
/// a property of user data.
pub fn encode_map(entries: &[(u64, Value)]) -> Vec<u8> {
    assert!(
        entries.windows(2).all(|w| w[0].0 < w[1].0),
        "canonical CBOR map keys must be strictly ascending"
    );
    let mut out = Vec::new();
    write_head(&mut out, 5, entries.len() as u64);
    for (key, value) in entries {
        write_head(&mut out, 0, *key);
        write_value(&mut out, value);
    }
    out
}

fn write_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Uint(n) => write_head(out, 0, *n),
        Value::Bytes(b) => {
            write_head(out, 2, b.len() as u64);
            out.extend_from_slice(b);
        }
        Value::Text(s) => {
            write_head(out, 3, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            write_head(out, 4, items.len() as u64);
            for item in items {
                write_value(out, item);
            }
        }
        Value::Null => out.push(0xf6),
    }
}

/// Writes a major type with its argument in the shortest form.
fn write_head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    if n < 24 {
        out.push(m | n as u8);
    } else if n <= u8::MAX as u64 {
        out.push(m | 24);
        out.push(n as u8);
    } else if n <= u16::MAX as u64 {
        out.push(m | 25);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else if n <= u32::MAX as u64 {
        out.push(m | 26);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

/// Decodes a body and rejects anything that is not the canonical encoding.
pub fn decode_map(bytes: &[u8]) -> Result<Map, CborError> {
    use ciborium::value::Value as Cv;

    let parsed: Cv = match ciborium::de::from_reader(bytes) {
        Ok(v) => v,
        Err(e) => return err(format!("not valid CBOR: {e:?}")),
    };
    let Cv::Map(pairs) = parsed else {
        return err("body is not a map");
    };
    let mut map = Map::with_capacity(pairs.len());
    for (key, value) in pairs {
        let Cv::Integer(key) = key else {
            return err("map key is not an unsigned integer");
        };
        let Ok(key) = u64::try_from(i128::from(key)) else {
            return err("map key is not an unsigned integer");
        };
        if let Some((last, _)) = map.last()
            && *last >= key
        {
            return err("map keys are not strictly ascending");
        }
        map.push((key, convert(value)?));
    }
    if encode_map(&map) != bytes {
        return err("not the canonical encoding");
    }
    Ok(map)
}

fn convert(value: ciborium::value::Value) -> Result<Value, CborError> {
    use ciborium::value::Value as Cv;
    match value {
        Cv::Integer(i) => match u64::try_from(i128::from(i)) {
            Ok(n) => Ok(Value::Uint(n)),
            Err(_) => err("negative integer"),
        },
        Cv::Bytes(b) => Ok(Value::Bytes(b)),
        Cv::Text(s) => Ok(Value::Text(s)),
        Cv::Array(items) => Ok(Value::Array(
            items.into_iter().map(convert).collect::<Result<_, _>>()?,
        )),
        Cv::Null => Ok(Value::Null),
        Cv::Map(_) => err("nested map"),
        Cv::Float(_) => err("floating point number"),
        Cv::Bool(_) => err("boolean"),
        Cv::Tag(..) => err("tag"),
        _ => err("unsupported CBOR item"),
    }
}

impl Value {
    pub fn id(id: &ObjectId) -> Value {
        Value::Bytes(id.as_bytes().to_vec())
    }

    pub fn ids(ids: &[ObjectId]) -> Value {
        Value::Array(ids.iter().map(Value::id).collect())
    }

    pub fn into_uint(self, what: &str) -> Result<u64, CborError> {
        match self {
            Value::Uint(n) => Ok(n),
            _ => err(format!("{what} is not an unsigned integer")),
        }
    }

    pub fn into_text(self, what: &str) -> Result<String, CborError> {
        match self {
            Value::Text(s) => Ok(s),
            _ => err(format!("{what} is not text")),
        }
    }

    pub fn into_array(self, what: &str) -> Result<Vec<Value>, CborError> {
        match self {
            Value::Array(items) => Ok(items),
            _ => err(format!("{what} is not an array")),
        }
    }

    pub fn into_id(self, what: &str) -> Result<ObjectId, CborError> {
        match self {
            Value::Bytes(b) => match ObjectId::from_slice(&b) {
                Some(id) => Ok(id),
                None => err(format!("{what} is not 32 bytes")),
            },
            _ => err(format!("{what} is not a byte string")),
        }
    }

    pub fn into_ids(self, what: &str) -> Result<Vec<ObjectId>, CborError> {
        self.into_array(what)?
            .into_iter()
            .map(|v| v.into_id(what))
            .collect()
    }
}

/// Reads the fields of a decoded body in ascending key order.
pub struct Fields {
    entries: std::iter::Peekable<std::vec::IntoIter<(u64, Value)>>,
}

impl Fields {
    pub fn new(map: Map) -> Self {
        Fields {
            entries: map.into_iter().peekable(),
        }
    }

    /// Takes the value of `key` if it is the next field. Keys must be asked for in
    /// ascending order.
    pub fn take(&mut self, key: u64) -> Option<Value> {
        match self.entries.peek() {
            Some((k, _)) if *k == key => self.entries.next().map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn require(&mut self, key: u64, what: &str) -> Result<Value, CborError> {
        match self.take(key) {
            Some(v) => Ok(v),
            None => err(format!("missing required field {key} ({what})")),
        }
    }

    /// Fails if any field was not consumed, i.e. the body has an unknown key.
    pub fn finish(mut self) -> Result<(), CborError> {
        match self.entries.next() {
            Some((key, _)) => err(format!("unknown field {key}")),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn integers_use_the_shortest_form() {
        let cases: [(u64, &str); 9] = [
            (0, "00"),
            (23, "17"),
            (24, "1818"),
            (255, "18ff"),
            (256, "190100"),
            (65535, "19ffff"),
            (65536, "1a00010000"),
            (4294967296, "1b0000000100000000"),
            (u64::MAX, "1bffffffffffffffff"),
        ];
        for (n, expected) in cases {
            let bytes = encode_map(&[(0, Value::Uint(n))]);
            assert_eq!(bytes, hex(&format!("a100{expected}")), "n = {n}");
            assert_eq!(decode_map(&bytes).unwrap(), vec![(0, Value::Uint(n))]);
        }
    }

    #[test]
    fn encodes_every_value_kind() {
        let map = vec![
            (0, Value::Text("é".into())),
            (
                1,
                Value::Array(vec![Value::Uint(1), Value::Bytes(vec![0xde, 0xad])]),
            ),
            (
                3,
                Value::Array(vec![Value::Array(vec![
                    Value::Text("p".into()),
                    Value::Null,
                ])]),
            ),
            (24, Value::Bytes(vec![])),
        ];
        let bytes = encode_map(&map);
        assert_eq!(
            bytes,
            hex("a4 00 62c3a9 01 82 01 42dead 03 81 82 6170 f6 1818 40")
        );
        assert_eq!(decode_map(&bytes).unwrap(), map);
    }

    #[test]
    fn rejects_non_canonical_input() {
        let cases: [(&str, &str); 19] = [
            ("non-shortest uint value", "a1 00 1805"),
            ("non-shortest uint key", "a1 1800 05"),
            ("non-shortest length", "a1 00 5801 aa"),
            ("non-shortest map length", "b801 00 05"),
            ("indefinite array", "a1 00 9f 01 ff"),
            ("indefinite map", "bf 00 05 ff"),
            ("indefinite bytes", "a1 00 5f 41aa ff"),
            ("indefinite text", "a1 00 7f 6161 ff"),
            ("unsorted keys", "a2 01 00 00 00"),
            ("duplicate keys", "a2 00 00 00 00"),
            ("float", "a1 00 f93c00"),
            ("tag", "a1 00 c1 00"),
            ("negative integer", "a1 00 20"),
            ("boolean", "a1 00 f5"),
            ("nested map", "a1 00 a0"),
            ("text key", "a1 6161 00"),
            ("trailing bytes", "a1 00 05 00"),
            ("top-level array", "80"),
            ("truncated", "a2 00 05"),
        ];
        for (name, bytes) in cases {
            assert!(decode_map(&hex(bytes)).is_err(), "{name} must be rejected");
        }
        assert!(decode_map(&[]).is_err());
    }

    #[test]
    fn invalid_utf8_text_is_rejected() {
        assert!(decode_map(&hex("a1 00 62 c328")).is_err());
    }

    #[test]
    fn fields_reader_rejects_unknown_keys() {
        let mut f = Fields::new(vec![(0, Value::Uint(1)), (9, Value::Uint(2))]);
        assert_eq!(f.take(0), Some(Value::Uint(1)));
        assert_eq!(f.take(1), None);
        assert!(f.finish().is_err());
    }

    #[test]
    #[should_panic(expected = "strictly ascending")]
    fn encoder_refuses_unsorted_keys() {
        encode_map(&[(1, Value::Null), (0, Value::Null)]);
    }
}
