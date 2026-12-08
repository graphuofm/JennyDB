//! Object bodies come from the database, where another agent may have written them.
//! Decoding must never panic, and whatever decodes must be canonical: encoding it again
//! gives back the same bytes, so one object has one id.
#![no_main]

use jennydb_core::{Blob, Commit, Node};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(node) = Node::decode(data) {
        assert_eq!(node.encode().expect("a decoded node encodes"), data);
    }
    if let Ok(commit) = Commit::decode(data) {
        assert_eq!(commit.encode().expect("a decoded commit encodes"), data);
    }
    if let Ok(blob) = Blob::decode(data) {
        assert_eq!(blob.encode().expect("a decoded blob encodes"), data);
    }
    let _ = jennydb_core::cbor::decode_map(data);
});
