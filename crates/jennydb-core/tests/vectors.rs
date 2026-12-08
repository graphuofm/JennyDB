//! Checks the frozen format vectors in `testdata/vectors/` (SPEC 4.8).
//!
//! Everything is read from the files: the input is re-encoded and must give exactly
//! the recorded bytes and ids, and the recorded bytes must decode and re-encode to
//! themselves. If this test fails, the byte format changed. Do not regenerate the
//! vectors to make it pass: stop and ask a human.

#[path = "support/vectors.rs"]
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use jennydb_core::content::Blob;
use jennydb_core::id::to_hex;
use jennydb_core::{Commit, FORMAT_VERSION, Node, ObjectId, ObjectType};
use serde_json::Value;

/// The cases SPEC 4.8 requires.
const REQUIRED: [&str; 13] = [
    "chunk_empty",
    "chunk_hello",
    "content_65536",
    "content_65537",
    "blob_1mib",
    "node_full",
    "node_minimal",
    "node_json_split",
    "node_nfc",
    "commit_root",
    "commit_normal",
    "commit_merge",
    "commit_path_delete",
];

fn load() -> BTreeMap<String, Value> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/vectors");
    let mut vectors = BTreeMap::new();
    for entry in fs::read_dir(&dir).expect("testdata/vectors exists") {
        let path = entry.expect("dir entry").path();
        if path.extension().is_some_and(|e| e == "json") {
            let text = fs::read_to_string(&path).expect("read vector");
            assert!(text.is_ascii(), "{} must be ASCII-only", path.display());
            let vector: Value =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let name = vector["name"].as_str().expect("name").to_owned();
            assert_eq!(
                path.file_stem().unwrap().to_str().unwrap(),
                name,
                "file name matches name"
            );
            vectors.insert(name, vector);
        }
    }
    vectors
}

/// The id computed straight from the definition in SPEC 4.1, without `object_id`.
fn id_by_definition(type_tag: u8, body: &[u8]) -> String {
    let mut preimage = vec![type_tag, 0x01];
    preimage.extend_from_slice(body);
    blake3::hash(&preimage).to_hex().to_string()
}

fn type_tag(name: &str) -> u8 {
    match name {
        "chunk" => 1,
        "blob" => 2,
        "node" => 3,
        "commit" => 4,
        other => panic!("unknown object type {other}"),
    }
}

/// Checks one recorded object: its id follows from its bytes, and structured bodies
/// decode and re-encode to the same bytes.
fn check_object(name: &str, object_type: &str, id: &str, body_hex: Option<&str>) {
    let Some(body_hex) = body_hex else { return };
    let body = support::hex_decode(body_hex);
    assert_eq!(
        id_by_definition(type_tag(object_type), &body),
        id,
        "{name}: id of {object_type}"
    );
    let reencoded = match object_type {
        "chunk" => return,
        "blob" => Blob::decode(&body)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .encode(),
        "node" => Node::decode(&body)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .encode(),
        "commit" => Commit::decode(&body)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .encode(),
        other => panic!("unknown object type {other}"),
    };
    assert_eq!(
        to_hex(&reencoded.unwrap()),
        body_hex,
        "{name}: {object_type} re-encodes to itself"
    );
}

#[test]
fn required_vectors_are_present() {
    let vectors = load();
    for name in REQUIRED {
        assert!(
            vectors.contains_key(name),
            "missing vector {name}.json (SPEC 4.8)"
        );
    }
}

#[test]
fn vectors_match_the_implementation() {
    let vectors = load();
    assert!(!vectors.is_empty());
    for (name, vector) in &vectors {
        assert_eq!(vector["format_version"], FORMAT_VERSION, "{name}");
        let kind = vector["kind"].as_str().expect("kind");
        let actual =
            support::compute(kind, &vector["input"]).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            &actual, &vector["expected"],
            "{name}: the implementation no longer produces the frozen bytes.\n\
             The byte format is a hard contract (SPEC section 4). Stop and ask a human."
        );
    }
}

#[test]
fn recorded_bytes_hash_and_decode() {
    for (name, vector) in &load() {
        let expected = &vector["expected"];
        let kind = vector["kind"].as_str().unwrap();
        match kind {
            "chunk" => {
                check_object(
                    name,
                    "chunk",
                    expected["id"].as_str().unwrap(),
                    expected["body_hex"].as_str(),
                );
            }
            "commit" | "node" => {
                check_object(
                    name,
                    kind,
                    expected["id"].as_str().unwrap(),
                    expected["body_hex"].as_str(),
                );
            }
            _ => {}
        }
        for object in expected["objects"].as_array().into_iter().flatten() {
            check_object(
                name,
                object["type"].as_str().unwrap(),
                object["id"].as_str().unwrap(),
                object["body_hex"].as_str(),
            );
        }
    }
}

#[test]
fn blob_vectors_list_their_chunks_in_order() {
    for (name, vector) in &load() {
        if vector["kind"] != "content" {
            continue;
        }
        let expected = &vector["expected"];
        let objects = expected["objects"].as_array().unwrap();
        let total = vector["input"]["data"]["len"].as_u64().unwrap();
        if expected["ref"]["tag"] == 1 {
            assert_eq!(objects.len(), 1, "{name}");
            assert_eq!(objects[0]["len"].as_u64().unwrap(), total, "{name}");
            assert_eq!(objects[0]["id"], expected["ref"]["id"], "{name}");
            continue;
        }
        let blob = objects.last().unwrap();
        assert_eq!(blob["type"], "blob", "{name}");
        assert_eq!(blob["id"], expected["ref"]["id"], "{name}");
        let decoded =
            Blob::decode(&support::hex_decode(blob["body_hex"].as_str().unwrap())).unwrap();
        assert_eq!(decoded.total_len, total, "{name}");
        // The chunks are distinct here, so the object list is the chunk list in order.
        let listed: Vec<ObjectId> = objects[..objects.len() - 1]
            .iter()
            .map(|o| ObjectId::from_hex(o["id"].as_str().unwrap()).unwrap())
            .collect();
        assert_eq!(decoded.chunks, listed, "{name}");
        let sum: u64 = objects[..objects.len() - 1]
            .iter()
            .map(|o| o["len"].as_u64().unwrap())
            .sum();
        assert_eq!(sum, total, "{name}");
        for o in &objects[..objects.len() - 1] {
            assert!(o["len"].as_u64().unwrap() <= 65536, "{name}");
        }
    }
}

#[test]
fn the_root_commit_is_the_root_vector() {
    let vectors = load();
    let expected = &vectors["commit_root"]["expected"];
    assert_eq!(
        Commit::root().id().unwrap().to_hex(),
        expected["id"].as_str().unwrap()
    );
    assert_eq!(
        to_hex(&Commit::root().encode().unwrap()),
        expected["body_hex"].as_str().unwrap()
    );
    let _ = ObjectType::Commit;
}
