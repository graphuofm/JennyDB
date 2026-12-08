//! T3 property tests: chunking, compression, and JSON splitting.

use std::collections::HashMap;

use jennydb_core::compress::{Codec, compress, load_object};
use jennydb_core::content::{MAX_CHUNK_SIZE, ObjectSet, read_content, store_content};
use jennydb_core::json;
use jennydb_core::split::{SPLIT_THRESHOLD, json_refs, restore_json, split_json};
use jennydb_core::{
    ContentTag, Error, NodeInput, ObjectId, ObjectType, PayloadEncoding, object_id, prepare_node,
    read_payload,
};
use proptest::prelude::*;

fn owner() -> ObjectId {
    ObjectId::from_bytes([7; 32])
}

fn store_of(objects: &ObjectSet) -> HashMap<ObjectId, Vec<u8>> {
    objects
        .as_slice()
        .iter()
        .map(|o| (o.id, o.body.clone()))
        .collect()
}

fn fetch_from(
    map: &HashMap<ObjectId, Vec<u8>>,
) -> impl FnMut(ObjectType, &ObjectId) -> Result<Vec<u8>, Error> + '_ {
    |_, id| {
        map.get(id)
            .cloned()
            .ok_or_else(|| Error::corrupt(id, "missing"))
    }
}

// ---- random JSON ------------------------------------------------------------------------

fn arb_short_string() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "[ -~]{0,24}",
        2 => "\\PC{0,24}",
        1 => prop::collection::vec(any::<char>(), 0..12).prop_map(|v| v.into_iter().collect::<String>()),
    ]
}

/// A string grown from a short seed to at least `target` bytes.
fn grow(seed: &str, target: usize) -> String {
    let mut s = String::with_capacity(target + seed.len());
    while s.len() < target {
        s.push_str(seed);
    }
    s
}

fn arb_string() -> impl Strategy<Value = String> {
    prop_oneof![
        60 => arb_short_string(),
        // Around the 1024-byte threshold, in ASCII so the byte length is exact.
        6 => (1020usize..1030).prop_map(|n| "t".repeat(n)),
        // Clearly long, with arbitrary characters.
        12 => ("\\PC{1,10}", 1025usize..6000).prop_map(|(seed, n)| grow(&seed, n)),
        // Occasionally longer than one chunk, so the reference is a Blob.
        1 => ("[a-z]{3,9}", 65537usize..90000).prop_map(|(seed, n)| grow(&seed, n)),
    ]
}

fn arb_number() -> impl Strategy<Value = serde_json::Value> {
    prop_oneof![
        any::<i32>().prop_map(serde_json::Value::from),
        (-(1i64 << 53)..=(1i64 << 53)).prop_map(serde_json::Value::from),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(serde_json::Value::from),
        (-1000.0f64..1000.0).prop_map(serde_json::Value::from),
    ]
}

fn arb_json() -> impl Strategy<Value = serde_json::Value> {
    let leaf = prop_oneof![
        1 => Just(serde_json::Value::Null),
        1 => any::<bool>().prop_map(serde_json::Value::from),
        3 => arb_number(),
        6 => arb_string().prop_map(serde_json::Value::from),
    ];
    leaf.prop_recursive(4, 40, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(serde_json::Value::from),
            prop::collection::btree_map(arb_short_string(), inner, 0..6)
                .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
        ]
    })
}

/// Semantic equality: numbers compare by value, objects ignore key order.
fn same_json(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value as V;
    match (a, b) {
        (V::Number(x), V::Number(y)) => x.as_f64() == y.as_f64(),
        (V::Array(x), V::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_json(p, q))
        }
        (V::Object(x), V::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, p)| y.get(k).is_some_and(|q| same_json(p, q)))
        }
        _ => a == b,
    }
}

/// The long string values in a document, and the longest string left after splitting.
fn long_strings(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) if s.len() > SPLIT_THRESHOLD => out.push(s.clone()),
        serde_json::Value::Array(items) => items.iter().for_each(|i| long_strings(i, out)),
        serde_json::Value::Object(m) => m.values().for_each(|i| long_strings(i, out)),
        _ => {}
    }
}

proptest! {
    // T3 acceptance: 10,000 random JSON documents survive split + restore.
    #![proptest_config(ProptestConfig::with_cases(10_000))]

    #[test]
    fn split_then_restore_is_semantically_equal(doc in arb_json(), pretty in any::<bool>()) {
        let raw = if pretty {
            serde_json::to_vec_pretty(&doc).unwrap()
        } else {
            serde_json::to_vec(&doc).unwrap()
        };
        let mut objects = ObjectSet::new();
        let split = split_json(&raw, &mut objects).expect("generated documents always qualify");
        let map = store_of(&objects);

        // Every long string value was moved out, and nothing else.
        let mut expected = Vec::new();
        long_strings(&doc, &mut expected);
        expected.sort();
        expected.dedup();
        // The references are exactly the content references of those strings.
        let mut scratch = ObjectSet::new();
        let mut expected_refs = Vec::new();
        for s in &expected {
            let r = store_content(s.as_bytes(), &mut scratch);
            prop_assert_eq!(r.tag, ContentTag::for_len(s.len() as u64));
            prop_assert!(map.contains_key(&r.id));
            expected_refs.push(r);
        }
        let mut actual_refs = split.refs.clone();
        expected_refs.sort();
        actual_refs.sort();
        prop_assert_eq!(&actual_refs, &expected_refs);
        // Nothing but the moved-out strings (and their chunks) was stored.
        prop_assert_eq!(map.len(), scratch.len());
        let mut left = Vec::new();
        long_strings(&serde_json::from_slice(&split.content).unwrap(), &mut left);
        prop_assert!(left.is_empty(), "a long string was left in the split content");
        let listed = json_refs(&owner(), &split.content).unwrap();
        prop_assert_eq!(&listed.refs, &split.refs);
        let mut all_uses = Vec::new();
        long_strings(&doc, &mut all_uses);
        let all_bytes: u64 = all_uses.iter().map(|s| s.len() as u64).sum();
        prop_assert_eq!(listed.restored_string_bytes, all_bytes);

        // Restoring gives back the same JSON value, in JCS form.
        let restored = restore_json(&owner(), &split.content, &mut fetch_from(&map)).unwrap();
        let back: serde_json::Value = serde_json::from_slice(&restored).unwrap();
        prop_assert!(same_json(&doc, &back));
        prop_assert_eq!(&restored, &json::parse(&raw).unwrap().to_jcs());

        // Splitting is deterministic and does not depend on layout.
        let mut objects2 = ObjectSet::new();
        let again = split_json(&serde_json::to_vec(&back).unwrap(), &mut objects2).unwrap();
        prop_assert_eq!(again, split);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn json_nodes_round_trip_through_prepare_and_read(doc in arb_json()) {
        let raw = serde_json::to_vec_pretty(&doc).unwrap();
        let input = NodeInput {
            content: Some(&raw),
            content_type: Some("application/json"),
            ..NodeInput::new("trace")
        };
        let prepared = prepare_node(&input).unwrap();
        prop_assert_eq!(prepared.node.payload.as_ref().unwrap().encoding, PayloadEncoding::JsonSplit);
        let map: HashMap<ObjectId, Vec<u8>> =
            prepared.objects.iter().map(|o| (o.id, o.body.clone())).collect();
        // Every reference recorded for the object_refs table points at a prepared object.
        for o in &prepared.objects {
            prop_assert_eq!(object_id(o.object_type, &o.body), o.id);
            for r in &o.refs {
                prop_assert!(map.contains_key(r));
            }
        }
        let restored = read_payload(&prepared.id, &prepared.node, &mut fetch_from(&map)).unwrap().unwrap();
        let back: serde_json::Value = serde_json::from_slice(&restored).unwrap();
        prop_assert!(same_json(&doc, &back));
    }

    #[test]
    fn content_round_trips_at_any_size(
        len in prop_oneof![
            0usize..2000,
            (MAX_CHUNK_SIZE - 3)..(MAX_CHUNK_SIZE + 4),
            MAX_CHUNK_SIZE..400_000,
        ],
        seed in any::<u64>(),
        compressible in any::<bool>(),
    ) {
        let mut data = vec![0u8; len];
        blake3::Hasher::new().update(&seed.to_le_bytes()).finalize_xof().fill(&mut data);
        if compressible {
            data.iter_mut().for_each(|b| *b &= 0x03);
        }
        let mut objects = ObjectSet::new();
        let r = store_content(&data, &mut objects);
        prop_assert_eq!(r.tag, if len <= MAX_CHUNK_SIZE { ContentTag::Chunk } else { ContentTag::Blob });
        for o in objects.as_slice() {
            if o.object_type == ObjectType::Chunk {
                prop_assert!(o.body.len() <= MAX_CHUNK_SIZE);
            }
        }
        let map = store_of(&objects);
        prop_assert_eq!(read_content(&r, &mut fetch_from(&map)).unwrap(), data);
    }

    #[test]
    fn compression_round_trips_and_follows_the_rule(
        len in 0usize..5000,
        seed in any::<u64>(),
        mask in prop_oneof![Just(0xffu8), Just(0x0f), Just(0x01), Just(0x00)],
    ) {
        let mut data = vec![0u8; len];
        blake3::Hasher::new().update(&seed.to_le_bytes()).finalize_xof().fill(&mut data);
        data.iter_mut().for_each(|b| *b &= mask);
        let id = object_id(ObjectType::Chunk, &data);
        let (codec, stored) = compress(&data);
        match codec {
            Codec::Raw => prop_assert_eq!(&*stored, &data[..]),
            Codec::Zstd => {
                prop_assert!(len >= 256);
                prop_assert!(stored.len() * 100 <= len * 95);
            }
        }
        let back = load_object(&id, ObjectType::Chunk, codec.number(), len, &stored).unwrap();
        prop_assert_eq!(back, data);
    }
}
