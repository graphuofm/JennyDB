//! Object ids (SPEC 4.1).
//!
//! `object_id = BLAKE3-256(type_tag || format_version || body)`

use std::fmt;

/// The format version byte hashed into every object id. Fixed at `0x01`.
pub const FORMAT_VERSION: u8 = 0x01;
/// Length of an object id in bytes.
pub const ID_LEN: usize = 32;
/// Length of a short id in hex characters.
pub const SHORT_ID_LEN: usize = 12;

/// The four object types. The tag takes part in the hash, so a Chunk and a Node
/// with identical bytes never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjectType {
    Chunk = 1,
    Blob = 2,
    Node = 3,
    Commit = 4,
}

impl ObjectType {
    pub fn tag(self) -> u8 {
        self as u8
    }

    pub fn from_tag(tag: u8) -> Option<ObjectType> {
        match tag {
            1 => Some(ObjectType::Chunk),
            2 => Some(ObjectType::Blob),
            3 => Some(ObjectType::Node),
            4 => Some(ObjectType::Commit),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ObjectType::Chunk => "chunk",
            ObjectType::Blob => "blob",
            ObjectType::Node => "node",
            ObjectType::Commit => "commit",
        }
    }
}

/// A 32-byte object id. Ordering is bytewise, which is the order used everywhere
/// the format says "ascending".
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId([u8; ID_LEN]);

impl ObjectId {
    pub const fn from_bytes(bytes: [u8; ID_LEN]) -> Self {
        ObjectId(bytes)
    }

    /// `None` unless `bytes` is exactly 32 bytes long.
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        <[u8; ID_LEN]>::try_from(bytes).ok().map(ObjectId)
    }

    /// Parses the text form: exactly 64 lowercase hex characters.
    pub fn from_hex(hex: &str) -> Option<Self> {
        let hex = hex.as_bytes();
        if hex.len() != ID_LEN * 2 {
            return None;
        }
        let mut out = [0u8; ID_LEN];
        for (byte, pair) in out.iter_mut().zip(hex.as_chunks::<2>().0) {
            *byte = (hex_val(pair[0])? << 4) | hex_val(pair[1])?;
        }
        Some(ObjectId(out))
    }

    pub fn as_bytes(&self) -> &[u8; ID_LEN] {
        &self.0
    }

    /// 64 lowercase hex characters.
    pub fn to_hex(&self) -> String {
        to_hex(&self.0)
    }

    /// The first 12 hex characters.
    pub fn short(&self) -> String {
        let mut s = self.to_hex();
        s.truncate(SHORT_ID_LEN);
        s
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({})", self.to_hex())
    }
}

/// Computes the id of an object from its type and body.
pub fn object_id(object_type: ObjectType, body: &[u8]) -> ObjectId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&[object_type.tag(), FORMAT_VERSION]);
    hasher.update(body);
    ObjectId(*hasher.finalize().as_bytes())
}

/// Lowercase hex of arbitrary bytes.
pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    s
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_is_blake3_of_tag_version_body() {
        let expected = blake3::hash(&[0x01, 0x01, b'h', b'i']);
        assert_eq!(
            object_id(ObjectType::Chunk, b"hi").as_bytes(),
            expected.as_bytes()
        );
    }

    #[test]
    fn type_tag_takes_part_in_the_hash() {
        let ids: Vec<_> = [
            ObjectType::Chunk,
            ObjectType::Blob,
            ObjectType::Node,
            ObjectType::Commit,
        ]
        .into_iter()
        .map(|t| object_id(t, b"same bytes"))
        .collect();
        for i in 0..ids.len() {
            for j in i + 1..ids.len() {
                assert_ne!(ids[i], ids[j]);
            }
        }
    }

    #[test]
    fn hex_round_trip_and_short_id() {
        let id = object_id(ObjectType::Chunk, b"");
        let hex = id.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(ObjectId::from_hex(&hex), Some(id));
        assert_eq!(id.short(), &hex[..12]);
        assert_eq!(format!("{id}"), hex);
    }

    #[test]
    fn from_hex_is_strict() {
        let hex = object_id(ObjectType::Chunk, b"").to_hex();
        assert_eq!(ObjectId::from_hex(&hex.to_uppercase()), None);
        assert_eq!(ObjectId::from_hex(&hex[..62]), None);
        assert_eq!(ObjectId::from_hex(&format!("{}zz", &hex[..62])), None);
        assert_eq!(ObjectId::from_slice(&[0u8; 31]), None);
    }

    #[test]
    fn tags_round_trip() {
        for tag in 0u8..=255 {
            match ObjectType::from_tag(tag) {
                Some(t) => assert_eq!(t.tag(), tag),
                None => assert!(!(1..=4).contains(&tag)),
            }
        }
    }
}
