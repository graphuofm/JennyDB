//! Content storage: Chunks, FastCDC chunking and Blobs (SPEC 4.3).
//!
//! - Content of at most 65536 bytes is one Chunk.
//! - Larger content is cut with FastCDC 2020 (min 4096, avg 16384, max 65536,
//!   normalization level 1) and described by a Blob: `{0: total length, 1: [chunk ids]}`.
//! - A content reference is `[type_tag, id]` with tag 1 (Chunk) or 2 (Blob).

use std::collections::HashSet;

use crate::cbor::{self, Fields, Value};
use crate::error::Error;
use crate::id::{ObjectId, ObjectType, object_id};

/// Largest Chunk, and the largest content stored without a Blob.
pub const MAX_CHUNK_SIZE: usize = 65536;
pub const CDC_MIN_SIZE: usize = 4096;
pub const CDC_AVG_SIZE: usize = 16384;
pub const CDC_MAX_SIZE: usize = 65536;
/// Most memory reserved up front on the word of a length field read from storage.
pub(crate) const PREALLOC_LIMIT: usize = 1 << 20;

/// What a content reference points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContentTag {
    Chunk = 1,
    Blob = 2,
}

impl ContentTag {
    pub fn object_type(self) -> ObjectType {
        match self {
            ContentTag::Chunk => ObjectType::Chunk,
            ContentTag::Blob => ObjectType::Blob,
        }
    }

    /// The tag that content of `len` bytes is stored under.
    pub fn for_len(len: u64) -> ContentTag {
        if len <= MAX_CHUNK_SIZE as u64 {
            ContentTag::Chunk
        } else {
            ContentTag::Blob
        }
    }
}

/// A content reference: `[type_tag, id]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentRef {
    pub tag: ContentTag,
    pub id: ObjectId,
}

impl ContentRef {
    pub(crate) fn to_value(self) -> Value {
        Value::Array(vec![Value::Uint(self.tag as u64), Value::id(&self.id)])
    }

    pub(crate) fn from_value(value: Value, what: &str) -> Result<ContentRef, cbor::CborError> {
        let mut items = value.into_array(what)?.into_iter();
        let (Some(tag), Some(id), None) = (items.next(), items.next(), items.next()) else {
            return Err(cbor::CborError(format!("{what} is not a [tag, id] pair")));
        };
        let tag = match tag.into_uint(what)? {
            1 => ContentTag::Chunk,
            2 => ContentTag::Blob,
            other => return Err(cbor::CborError(format!("{what} has unknown tag {other}"))),
        };
        Ok(ContentRef {
            tag,
            id: id.into_id(what)?,
        })
    }
}

/// An object that is ready to be written: its id, type, raw (uncompressed) bytes, and
/// the objects it references (for the `object_refs` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingObject {
    pub id: ObjectId,
    pub object_type: ObjectType,
    pub body: Vec<u8>,
    pub refs: Vec<ObjectId>,
}

/// Collects pending objects in insertion order, keeping one copy of each id.
#[derive(Debug, Default)]
pub struct ObjectSet {
    objects: Vec<PendingObject>,
    seen: HashSet<ObjectId>,
}

impl ObjectSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an object unless one with the same id is already present.
    pub fn insert(&mut self, object: PendingObject) {
        if self.seen.insert(object.id) {
            self.objects.push(object);
        }
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.seen.contains(id)
    }

    pub fn len(&self) -> usize {
        self.objects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    pub fn as_slice(&self) -> &[PendingObject] {
        &self.objects
    }

    pub fn into_vec(self) -> Vec<PendingObject> {
        self.objects
    }
}

/// A Blob: the manifest of content larger than one Chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub total_len: u64,
    pub chunks: Vec<ObjectId>,
}

impl Blob {
    /// Checks the rules that follow from 4.3: a Blob exists only for content larger than
    /// one Chunk, and no chunk is larger than 65536 bytes.
    fn validate(&self) -> Result<(), String> {
        let max = MAX_CHUNK_SIZE as u64;
        if self.total_len <= max {
            return Err(format!("a blob must describe more than {max} bytes"));
        }
        let n = self.chunks.len() as u64;
        if n < 2 || self.total_len > n.saturating_mul(max) {
            return Err("chunk list is too short for the total length".to_owned());
        }
        // Every chunk but the last is at least the FastCDC minimum, and the last is not
        // empty, so the content is longer than (n - 1) minimum-size chunks.
        if self.total_len <= (n - 1).saturating_mul(CDC_MIN_SIZE as u64) {
            return Err("chunk list is too long for the total length".to_owned());
        }
        Ok(())
    }

    /// Encodes the Blob body.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()
            .map_err(|e| Error::invalid_argument("blob", e))?;
        Ok(cbor::encode_map(&[
            (0, Value::Uint(self.total_len)),
            (1, Value::ids(&self.chunks)),
        ]))
    }

    /// Decodes a Blob body, rejecting any non-canonical encoding (`CORRUPT_OBJECT`).
    pub fn decode(body: &[u8]) -> Result<Blob, Error> {
        let corrupt = |detail: String| Error::corrupt(&object_id(ObjectType::Blob, body), detail);
        let parse = || -> Result<Blob, cbor::CborError> {
            let mut f = Fields::new(cbor::decode_map(body)?);
            let total_len = f.require(0, "total length")?.into_uint("total length")?;
            let chunks = f.require(1, "chunks")?.into_ids("chunk id")?;
            f.finish()?;
            Ok(Blob { total_len, chunks })
        };
        let blob = parse().map_err(|e| corrupt(e.0))?;
        blob.validate().map_err(corrupt)?;
        Ok(blob)
    }
}

/// Stores `data` as content: adds the Chunk (and Blob) objects to `objects` and returns
/// the content reference. Nothing is written anywhere; this is pure.
pub fn store_content(data: &[u8], objects: &mut ObjectSet) -> ContentRef {
    if data.len() <= MAX_CHUNK_SIZE {
        return ContentRef {
            tag: ContentTag::Chunk,
            id: insert_chunk(data, objects),
        };
    }
    let chunker = fastcdc::v2020::FastCDC::new(data, CDC_MIN_SIZE, CDC_AVG_SIZE, CDC_MAX_SIZE);
    let chunks: Vec<ObjectId> = chunker
        .map(|c| insert_chunk(&data[c.offset..c.offset + c.length], objects))
        .collect();
    let blob = Blob {
        total_len: data.len() as u64,
        chunks,
    };
    let body = cbor::encode_map(&[
        (0, Value::Uint(blob.total_len)),
        (1, Value::ids(&blob.chunks)),
    ]);
    let id = object_id(ObjectType::Blob, &body);
    let mut refs = blob.chunks;
    refs.sort_unstable();
    refs.dedup();
    objects.insert(PendingObject {
        id,
        object_type: ObjectType::Blob,
        body,
        refs,
    });
    ContentRef {
        tag: ContentTag::Blob,
        id,
    }
}

fn insert_chunk(data: &[u8], objects: &mut ObjectSet) -> ObjectId {
    let id = object_id(ObjectType::Chunk, data);
    if !objects.contains(&id) {
        objects.insert(PendingObject {
            id,
            object_type: ObjectType::Chunk,
            body: data.to_vec(),
            refs: Vec::new(),
        });
    }
    id
}

/// Checks that `body` hashes to `id` (SPEC 4.7: verify on every read).
pub fn verify_object(id: &ObjectId, object_type: ObjectType, body: &[u8]) -> Result<(), Error> {
    if object_id(object_type, body) == *id {
        Ok(())
    } else {
        Err(Error::corrupt(
            id,
            format!("content does not hash to this {} id", object_type.name()),
        ))
    }
}

/// Reads content back. `fetch` returns the raw (decompressed) bytes of an object; every
/// object is verified against its id here, so `fetch` does not have to.
pub fn read_content<F>(reference: &ContentRef, fetch: &mut F) -> Result<Vec<u8>, Error>
where
    F: FnMut(ObjectType, &ObjectId) -> Result<Vec<u8>, Error>,
{
    match reference.tag {
        ContentTag::Chunk => read_chunk(&reference.id, fetch),
        ContentTag::Blob => {
            let body = fetch(ObjectType::Blob, &reference.id)?;
            verify_object(&reference.id, ObjectType::Blob, &body)?;
            let blob = Blob::decode(&body)?;
            // The length is claimed by stored data: use it as a hint only up to a bound,
            // and stop as soon as the chunks exceed it.
            let hint = blob.total_len.min(PREALLOC_LIMIT as u64) as usize;
            let mut out = Vec::with_capacity(hint);
            let last = blob.chunks.len() - 1;
            for (i, chunk) in blob.chunks.iter().enumerate() {
                let data = read_chunk(chunk, fetch)?;
                // The chunker never produces an empty chunk, nor one below its minimum
                // size except at the very end. Another cut of the same content would be
                // the same content under a different Blob id.
                let min = if i == last { 1 } else { CDC_MIN_SIZE };
                if data.len() < min {
                    return Err(Error::corrupt(
                        &reference.id,
                        "a chunk is smaller than the chunker produces",
                    ));
                }
                out.extend_from_slice(&data);
                if out.len() as u64 > blob.total_len {
                    break;
                }
            }
            if out.len() as u64 != blob.total_len {
                return Err(Error::corrupt(
                    &reference.id,
                    "chunks do not add up to the blob length",
                ));
            }
            Ok(out)
        }
    }
}

fn read_chunk<F>(id: &ObjectId, fetch: &mut F) -> Result<Vec<u8>, Error>
where
    F: FnMut(ObjectType, &ObjectId) -> Result<Vec<u8>, Error>,
{
    let data = fetch(ObjectType::Chunk, id)?;
    verify_object(id, ObjectType::Chunk, &data)?;
    if data.len() > MAX_CHUNK_SIZE {
        return Err(Error::corrupt(id, "chunk is larger than 65536 bytes"));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use std::collections::HashMap;

    pub(crate) fn pseudo_random(len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        blake3::Hasher::new()
            .update(b"jennydb-test")
            .finalize_xof()
            .fill(&mut out);
        out
    }

    fn store(objects: &ObjectSet) -> HashMap<ObjectId, Vec<u8>> {
        objects
            .as_slice()
            .iter()
            .map(|o| (o.id, o.body.clone()))
            .collect()
    }

    fn fetcher(
        map: &HashMap<ObjectId, Vec<u8>>,
    ) -> impl FnMut(ObjectType, &ObjectId) -> Result<Vec<u8>, Error> + '_ {
        |_, id| {
            map.get(id)
                .cloned()
                .ok_or_else(|| Error::corrupt(id, "missing"))
        }
    }

    #[test]
    fn small_content_is_one_chunk() {
        for len in [0usize, 1, 5, 4096, 65535, 65536] {
            let data = pseudo_random(len);
            let mut objects = ObjectSet::new();
            let r = store_content(&data, &mut objects);
            assert_eq!(r.tag, ContentTag::Chunk, "len {len}");
            assert_eq!(r.id, object_id(ObjectType::Chunk, &data));
            assert_eq!(objects.len(), 1);
            assert_eq!(objects.as_slice()[0].body, data);
            let map = store(&objects);
            assert_eq!(read_content(&r, &mut fetcher(&map)).unwrap(), data);
        }
    }

    #[test]
    fn boundary_65537_becomes_a_blob() {
        let data = pseudo_random(65537);
        let mut objects = ObjectSet::new();
        let r = store_content(&data, &mut objects);
        assert_eq!(r.tag, ContentTag::Blob);
        let blob_obj = objects.as_slice().last().unwrap();
        assert_eq!(blob_obj.object_type, ObjectType::Blob);
        assert_eq!(blob_obj.id, r.id);
        let blob = Blob::decode(&blob_obj.body).unwrap();
        assert_eq!(blob.total_len, 65537);
        assert!(blob.chunks.len() >= 2);
        let map = store(&objects);
        assert_eq!(read_content(&r, &mut fetcher(&map)).unwrap(), data);
    }

    #[test]
    fn chunks_respect_the_fastcdc_parameters() {
        let data = pseudo_random(1 << 20);
        let mut objects = ObjectSet::new();
        let r = store_content(&data, &mut objects);
        let map = store(&objects);
        let blob = Blob::decode(&map[&r.id]).unwrap();
        let lens: Vec<usize> = blob.chunks.iter().map(|c| map[c].len()).collect();
        assert_eq!(lens.iter().sum::<usize>(), 1 << 20);
        for (i, len) in lens.iter().enumerate() {
            assert!(*len <= MAX_CHUNK_SIZE);
            if i + 1 < lens.len() {
                assert!(*len >= CDC_MIN_SIZE, "chunk {i} is {len} bytes");
            }
        }
        // Concatenating the chunks in order gives back the content.
        let joined: Vec<u8> = blob.chunks.iter().flat_map(|c| map[c].clone()).collect();
        assert_eq!(joined, data);
    }

    #[test]
    fn repeated_chunks_are_stored_once() {
        // Zeros never hit a cut point, so every chunk is the same 65536 zero bytes.
        let data = vec![0u8; 4 * 65536];
        let mut objects = ObjectSet::new();
        let r = store_content(&data, &mut objects);
        assert_eq!(objects.len(), 2, "one chunk and one blob");
        let blob_obj = objects.as_slice().last().unwrap();
        assert_eq!(Blob::decode(&blob_obj.body).unwrap().chunks.len(), 4);
        assert_eq!(blob_obj.refs.len(), 1);
        let map = store(&objects);
        assert_eq!(read_content(&r, &mut fetcher(&map)).unwrap(), data);
    }

    #[test]
    fn an_edit_only_changes_nearby_chunks() {
        let a = pseudo_random(1 << 20);
        let mut b = a.clone();
        b[500_000] ^= 0xff;
        let (mut oa, mut ob) = (ObjectSet::new(), ObjectSet::new());
        store_content(&a, &mut oa);
        store_content(&b, &mut ob);
        let ids_a: HashSet<_> = oa.as_slice().iter().map(|o| o.id).collect();
        let fresh = ob
            .as_slice()
            .iter()
            .filter(|o| !ids_a.contains(&o.id))
            .count();
        assert!(fresh <= 4, "{fresh} objects changed after a one-byte edit");
    }

    #[test]
    fn blob_decode_is_strict() {
        let id = object_id(ObjectType::Chunk, b"x");
        let good = Blob {
            total_len: 70000,
            chunks: vec![id, id],
        };
        let body = good.encode().unwrap();
        assert_eq!(Blob::decode(&body).unwrap(), good);

        // Too small for a blob, too few chunks, too long for the chunk count.
        for blob in [
            Blob {
                total_len: 65536,
                chunks: vec![id, id],
            },
            Blob {
                total_len: 70000,
                chunks: vec![id],
            },
            Blob {
                total_len: 2 * 65536 + 1,
                chunks: vec![id, id],
            },
            // 30 chunks cannot describe 70000 bytes: 29 of them are at least 4096 bytes.
            Blob {
                total_len: 70000,
                chunks: vec![id; 30],
            },
        ] {
            assert_eq!(blob.encode().unwrap_err().code, ErrorCode::InvalidArgument);
            let raw = cbor::encode_map(&[
                (0, Value::Uint(blob.total_len)),
                (1, Value::ids(&blob.chunks)),
            ]);
            assert_eq!(
                Blob::decode(&raw).unwrap_err().code,
                ErrorCode::CorruptObject
            );
        }

        // Unknown field, wrong id length, missing field.
        let extra = cbor::encode_map(&[
            (0, Value::Uint(70000)),
            (1, Value::ids(&[id, id])),
            (2, Value::Uint(0)),
        ]);
        assert_eq!(
            Blob::decode(&extra).unwrap_err().code,
            ErrorCode::CorruptObject
        );
        let short_id = cbor::encode_map(&[
            (0, Value::Uint(70000)),
            (
                1,
                Value::Array(vec![Value::Bytes(vec![0; 31]), Value::Bytes(vec![0; 32])]),
            ),
        ]);
        assert_eq!(
            Blob::decode(&short_id).unwrap_err().code,
            ErrorCode::CorruptObject
        );
        let missing = cbor::encode_map(&[(0, Value::Uint(70000))]);
        assert_eq!(
            Blob::decode(&missing).unwrap_err().code,
            ErrorCode::CorruptObject
        );
    }

    #[test]
    fn other_cuts_of_the_same_content_are_rejected_on_read() {
        // 70000 bytes cut as 1 + 65536 + 4463: readable in principle, but not what the
        // chunker produces, so it would be a second id for the same content.
        let data = vec![b'a'; 70000];
        for parts in [
            vec![&data[..1], &data[1..65537], &data[65537..]],
            vec![&data[..65536], &data[65536..], &data[..0]], // an empty last chunk
        ] {
            let mut objects = ObjectSet::new();
            let ids: Vec<ObjectId> = parts
                .iter()
                .map(|p| store_content(p, &mut objects).id)
                .collect();
            let body = Blob {
                total_len: 70000,
                chunks: ids,
            }
            .encode()
            .unwrap();
            let blob_id = object_id(ObjectType::Blob, &body);
            let mut map = store(&objects);
            map.insert(blob_id, body);
            let r = ContentRef {
                tag: ContentTag::Blob,
                id: blob_id,
            };
            let e = read_content(&r, &mut fetcher(&map)).unwrap_err();
            assert_eq!(e.code, ErrorCode::CorruptObject);
        }
    }

    #[test]
    fn reading_detects_tampering() {
        let data = pseudo_random(200_000);
        let mut objects = ObjectSet::new();
        let r = store_content(&data, &mut objects);
        let mut map = store(&objects);
        let victim = objects.as_slice()[0].id;
        map.get_mut(&victim).unwrap()[0] ^= 1;
        let e = read_content(&r, &mut fetcher(&map)).unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptObject);
        assert!(e.hint.contains(&victim.to_hex()));
    }
}
