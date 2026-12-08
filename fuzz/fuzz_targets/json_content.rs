//! JSON content: parsing, canonical form, structural splitting and restoring.
//! Whatever is accepted on the way in must come back out, and the canonical form must
//! be stable.
#![no_main]

use std::collections::HashMap;

use jennydb_core::{Error, NodeInput, ObjectId, ObjectType, json, prepare_node, read_payload};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(value) = json::parse(data) {
        let canonical = value.to_jcs();
        let again = json::parse(&canonical).expect("canonical JSON parses");
        assert_eq!(again.to_jcs(), canonical, "the canonical form is stable");
    }
    let owner = ObjectId::from_slice(&[7u8; 32]).expect("32 bytes");
    let _ = jennydb_core::split::json_refs(&owner, data);

    let input = NodeInput {
        content: Some(data),
        content_type: Some("application/json"),
        ..NodeInput::new("fuzz")
    };
    if let Ok(prepared) = prepare_node(&input) {
        let store: HashMap<ObjectId, Vec<u8>> = prepared
            .objects
            .iter()
            .map(|o| (o.id, o.body.clone()))
            .collect();
        let mut fetch = |_: ObjectType, id: &ObjectId| {
            store
                .get(id)
                .cloned()
                .ok_or_else(|| Error::corrupt(id, "missing"))
        };
        let read = read_payload(&prepared.id, &prepared.node, &mut fetch)
            .expect("what was written can be read")
            .expect("it has content");
        assert_eq!(prepared.payload_size, Some(read.len() as u64));
        // Writing what was read gives the same node: reading is a fixed point.
        let again = prepare_node(&NodeInput {
            content: Some(&read),
            content_type: Some("application/json"),
            ..NodeInput::new("fuzz")
        })
        .expect("what was read can be written");
        assert_eq!(again.id, prepared.id);
    }
});
