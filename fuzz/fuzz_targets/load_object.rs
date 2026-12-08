//! Stored objects: codec, claimed size and data are all untrusted. Loading must never
//! panic and must never produce more than the claimed size.
#![no_main]

use jennydb_core::compress::load_object;
use jennydb_core::{ObjectId, ObjectType};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let [codec, kind, s0, s1, s2, rest @ ..] = data else {
        return;
    };
    let object_type = match kind % 4 {
        0 => ObjectType::Chunk,
        1 => ObjectType::Blob,
        2 => ObjectType::Node,
        _ => ObjectType::Commit,
    };
    let raw_size = usize::from(*s0) | usize::from(*s1) << 8 | usize::from(*s2) << 16;
    let id = ObjectId::from_slice(&[7u8; 32]).expect("32 bytes");
    if let Ok(raw) = load_object(&id, object_type, i16::from(*codec % 4), raw_size, rest) {
        assert!(raw.len() <= raw_size);
    }
});
