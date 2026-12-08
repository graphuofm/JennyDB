//! Storage compression (SPEC 4.7). Compression never affects an object id.
//!
//! - codec 0 = raw, codec 1 = zstd level 3.
//! - codec 1 is used when the object is at least 256 bytes and compresses to at most
//!   95% of its size; otherwise codec 0.
//! - On read, the decompressed bytes are hashed and compared with the id.

use std::borrow::Cow;

use crate::content::{MAX_CHUNK_SIZE, PREALLOC_LIMIT, verify_object};
use crate::error::Error;
use crate::id::{ObjectId, ObjectType};

pub const ZSTD_LEVEL: i32 = 3;
/// Objects shorter than this are never compressed.
pub const COMPRESS_MIN_LEN: usize = 256;

/// How an object's bytes are stored. The number is the `codec` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Raw = 0,
    Zstd = 1,
}

impl Codec {
    pub fn from_number(n: i16) -> Option<Codec> {
        match n {
            0 => Some(Codec::Raw),
            1 => Some(Codec::Zstd),
            _ => None,
        }
    }

    pub fn number(self) -> i16 {
        self as i16
    }
}

/// Chooses the codec for `raw` and returns the bytes to store.
pub fn compress(raw: &[u8]) -> (Codec, Cow<'_, [u8]>) {
    if raw.len() >= COMPRESS_MIN_LEN
        && let Ok(packed) = zstd::bulk::compress(raw, ZSTD_LEVEL)
        && packed.len() as u64 * 100 <= raw.len() as u64 * 95
    {
        return (Codec::Zstd, Cow::Owned(packed));
    }
    (Codec::Raw, Cow::Borrowed(raw))
}

/// Reverses [`compress`]. `raw_size` is the stored uncompressed size; a mismatch is
/// `CORRUPT_OBJECT`. Does not check the hash; see [`load_object`].
///
/// `raw_size` comes from storage and is not trusted: memory grows with the bytes that
/// are actually produced, never with the claimed size, and decompression stops one
/// byte past `raw_size`.
pub fn decompress(
    id: &ObjectId,
    codec: Codec,
    data: &[u8],
    raw_size: usize,
) -> Result<Vec<u8>, Error> {
    let raw = match codec {
        Codec::Raw => data.to_vec(),
        Codec::Zstd => {
            use std::io::Read;
            let failed =
                |e: std::io::Error| Error::corrupt(id, format!("zstd decompression failed ({e})"));
            let decoder = zstd::stream::read::Decoder::new(data).map_err(failed)?;
            let mut raw = Vec::with_capacity(raw_size.min(PREALLOC_LIMIT));
            decoder
                .take((raw_size as u64).saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(failed)?;
            raw
        }
    };
    if raw.len() != raw_size {
        return Err(Error::corrupt(id, "stored size does not match the data"));
    }
    Ok(raw)
}

/// The largest raw size an object of this type can have, where the format bounds it.
/// A stored `raw_size` above this is rejected before any decompression.
///
/// - Chunk: 65536 bytes (SPEC 4.3).
/// - Node: every field is bounded (kind, content type, 64 KiB attrs, 32767 derivation
///   sources), which adds up to less than 2 MiB.
/// - Blob and Commit: not bounded by the format (a Blob lists any number of chunks, a
///   Commit any number of paths), so only the bounded decompression above applies.
pub fn max_raw_size(object_type: ObjectType) -> Option<usize> {
    match object_type {
        ObjectType::Chunk => Some(MAX_CHUNK_SIZE),
        ObjectType::Node => Some(2 << 20),
        ObjectType::Blob | ObjectType::Commit => None,
    }
}

/// Turns a stored row back into verified raw bytes: decompress, then re-hash and compare
/// with the id.
pub fn load_object(
    id: &ObjectId,
    object_type: ObjectType,
    codec: i16,
    raw_size: usize,
    data: &[u8],
) -> Result<Vec<u8>, Error> {
    let codec = Codec::from_number(codec)
        .ok_or_else(|| Error::corrupt(id, format!("unknown codec {codec}")))?;
    if max_raw_size(object_type).is_some_and(|max| raw_size > max) {
        return Err(Error::corrupt(
            id,
            format!("{raw_size} bytes is too large for a {}", object_type.name()),
        ));
    }
    let raw = decompress(id, codec, data, raw_size)?;
    verify_object(id, object_type, &raw)?;
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::id::object_id;

    fn noise(len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        blake3::Hasher::new()
            .update(b"noise")
            .finalize_xof()
            .fill(&mut out);
        out
    }

    #[test]
    fn short_objects_stay_raw() {
        let data = vec![b'a'; 255];
        let (codec, stored) = compress(&data);
        assert_eq!(codec, Codec::Raw);
        assert_eq!(&*stored, &data[..]);
    }

    #[test]
    fn compressible_objects_use_zstd_from_256_bytes() {
        let data = vec![b'a'; 256];
        let (codec, stored) = compress(&data);
        assert_eq!(codec, Codec::Zstd);
        assert!(stored.len() * 100 <= data.len() * 95);
    }

    #[test]
    fn incompressible_objects_stay_raw() {
        let data = noise(10_000);
        let (codec, stored) = compress(&data);
        assert_eq!(codec, Codec::Raw);
        assert_eq!(stored.len(), data.len());
    }

    #[test]
    fn the_95_percent_rule_is_applied() {
        // Half noise, half zeros compresses to about 50%; noise with a short run of
        // zeros compresses to more than 95% and must stay raw.
        let mut half = noise(4000);
        half.extend(vec![0u8; 4000]);
        assert_eq!(compress(&half).0, Codec::Zstd);
        let mut barely = noise(4000);
        barely.extend(vec![0u8; 100]);
        let (codec, stored) = compress(&barely);
        let packed = zstd::bulk::compress(&barely, ZSTD_LEVEL).unwrap();
        let expect_zstd = packed.len() * 100 <= barely.len() * 95;
        assert_eq!(codec == Codec::Zstd, expect_zstd);
        assert_eq!(
            stored.len(),
            if expect_zstd {
                packed.len()
            } else {
                barely.len()
            }
        );
    }

    #[test]
    fn round_trip_and_verification() {
        // (type, bytes): Chunks are at most 65536 bytes, so the large cases are Blobs.
        let cases = [
            (ObjectType::Chunk, vec![]),
            (ObjectType::Chunk, b"hello".to_vec()),
            (ObjectType::Chunk, vec![7u8; 65536]),
            (ObjectType::Blob, vec![7u8; 100_000]),
            (ObjectType::Commit, noise(70_000)),
        ];
        for (object_type, data) in cases {
            let id = object_id(object_type, &data);
            let (codec, stored) = compress(&data);
            let back = load_object(&id, object_type, codec.number(), data.len(), &stored);
            assert_eq!(back.unwrap(), data);
        }
    }

    #[test]
    fn a_claimed_size_is_never_trusted() {
        // 64 MiB of zeros compresses to a few kilobytes: a decompression bomb.
        let bomb = zstd::bulk::compress(&vec![0u8; 64 << 20], ZSTD_LEVEL).unwrap();
        assert!(bomb.len() < 64 << 10);
        let id = object_id(ObjectType::Blob, b"whatever");
        let code = |r: Result<Vec<u8>, Error>| r.unwrap_err().code;

        // As a Chunk or Node it is refused on its size alone, before decompressing.
        for t in [ObjectType::Chunk, ObjectType::Node] {
            assert_eq!(
                code(load_object(&id, t, 1, 64 << 20, &bomb)),
                ErrorCode::CorruptObject
            );
        }
        assert_eq!(
            code(load_object(&id, ObjectType::Chunk, 1, 65537, &bomb)),
            ErrorCode::CorruptObject
        );

        // Claiming a small size stops decompression right after that size...
        assert_eq!(
            code(decompress(&id, Codec::Zstd, &bomb, 1000)),
            ErrorCode::CorruptObject
        );
        // ...and claiming a huge size reserves nothing up front and fails on the mismatch.
        let tiny = zstd::bulk::compress(&[7u8; 300], ZSTD_LEVEL).unwrap();
        assert_eq!(
            code(decompress(&id, Codec::Zstd, &tiny, usize::MAX >> 1)),
            ErrorCode::CorruptObject
        );
        assert_eq!(
            decompress(&id, Codec::Zstd, &tiny, 300).unwrap(),
            vec![7u8; 300]
        );
    }

    #[test]
    fn corruption_is_detected() {
        let data = vec![7u8; 1000];
        let id = object_id(ObjectType::Chunk, &data);
        let (codec, stored) = compress(&data);
        assert_eq!(codec, Codec::Zstd);

        let check =
            |r: Result<Vec<u8>, Error>| assert_eq!(r.unwrap_err().code, ErrorCode::CorruptObject);
        // Wrong type tag, wrong size, unknown codec, damaged data, wrong raw bytes.
        check(load_object(&id, ObjectType::Blob, 1, 1000, &stored));
        check(load_object(&id, ObjectType::Chunk, 1, 999, &stored));
        check(load_object(&id, ObjectType::Chunk, 1, 1001, &stored));
        check(load_object(&id, ObjectType::Chunk, 2, 1000, &stored));
        check(load_object(
            &id,
            ObjectType::Chunk,
            1,
            1000,
            &stored[..stored.len() - 1],
        ));
        check(load_object(
            &id,
            ObjectType::Chunk,
            0,
            1000,
            &vec![8u8; 1000],
        ));
        check(load_object(&id, ObjectType::Chunk, 0, 1000, &stored));
    }
}
