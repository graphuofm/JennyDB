//! Shared by `tests/vectors.rs` (checks the files) and `examples/gen_vectors.rs`
//! (writes them): how a vector's `input` is interpreted and what is recorded as
//! `expected`.
//!
//! Vector file layout:
//!
//! ```json
//! { "name": "...", "description": "...", "format_version": 1,
//!   "kind": "chunk" | "content" | "node" | "commit",
//!   "input": { ... }, "expected": { ... } }
//! ```
//!
//! Byte inputs use a small notation so large inputs stay readable:
//! `{"utf8": "text"}`, `{"hex": "00ff"}`, `{"xof_seed": "s", "len": n}` (the first `n`
//! bytes of `blake3::Hasher::new().update(s).finalize_xof()`),
//! `{"repeat": DATA, "times": n}` and `{"concat": [DATA, ...]}`.

use std::collections::HashMap;

use jennydb_core::content::{ObjectSet, store_content};
use jennydb_core::id::to_hex;
use jennydb_core::{
    Commit, Error, NodeInput, ObjectId, ObjectType, PendingObject, object_id, prepare_node,
    read_payload,
};
use serde_json::{Value, json};

/// Bodies up to this many bytes are written out in hex; larger ones are identified by
/// id and length only (their content is determined by the input).
pub const INLINE_BODY_LIMIT: usize = 4096;

pub fn hex_decode(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn id_of(v: &Value) -> ObjectId {
    ObjectId::from_hex(v.as_str().expect("id must be a string")).expect("id must be 64 hex chars")
}

fn ids_of(v: Option<&Value>) -> Vec<ObjectId> {
    v.map(|v| v.as_array().expect("id list").iter().map(id_of).collect())
        .unwrap_or_default()
}

/// Evaluates the byte notation described in the module docs.
pub fn eval_data(v: &Value) -> Vec<u8> {
    let obj = v.as_object().expect("data must be an object");
    if let Some(s) = obj.get("utf8") {
        s.as_str().expect("utf8").as_bytes().to_vec()
    } else if let Some(h) = obj.get("hex") {
        hex_decode(h.as_str().expect("hex"))
    } else if let Some(seed) = obj.get("xof_seed") {
        let len = obj["len"].as_u64().expect("len") as usize;
        let mut out = vec![0u8; len];
        blake3::Hasher::new()
            .update(seed.as_str().expect("xof_seed").as_bytes())
            .finalize_xof()
            .fill(&mut out);
        out
    } else if let Some(inner) = obj.get("repeat") {
        let times = obj["times"].as_u64().expect("times") as usize;
        eval_data(inner).repeat(times)
    } else if let Some(parts) = obj.get("concat") {
        parts
            .as_array()
            .expect("concat")
            .iter()
            .flat_map(eval_data)
            .collect()
    } else {
        panic!("unknown data notation: {v}");
    }
}

fn describe(o: &PendingObject) -> Value {
    let mut d = json!({ "type": o.object_type.name(), "id": o.id.to_hex(), "len": o.body.len() });
    if o.body.len() <= INLINE_BODY_LIMIT {
        d["body_hex"] = json!(to_hex(&o.body));
    }
    d
}

/// Computes the `expected` section for a vector from its `kind` and `input`.
pub fn compute(kind: &str, input: &Value) -> Result<Value, Error> {
    Ok(match kind {
        "chunk" => {
            let data = eval_data(&input["data"]);
            let o = PendingObject {
                id: object_id(ObjectType::Chunk, &data),
                object_type: ObjectType::Chunk,
                body: data,
                refs: vec![],
            };
            describe(&o)
        }
        "content" => {
            let data = eval_data(&input["data"]);
            let mut objects = ObjectSet::new();
            let r = store_content(&data, &mut objects);
            json!({
                "ref": { "tag": r.tag as u8, "id": r.id.to_hex() },
                "objects": objects.as_slice().iter().map(describe).collect::<Vec<_>>(),
            })
        }
        "node" => {
            let content = input.get("content").map(eval_data);
            let derived_from = ids_of(input.get("derived_from"));
            let node_input = NodeInput {
                kind: input["kind"].as_str().expect("kind"),
                content: content.as_deref(),
                content_type: input
                    .get("content_type")
                    .map(|v| v.as_str().expect("content_type")),
                attrs: input
                    .get("attrs")
                    .map(|v| v.as_str().expect("attrs is JSON text")),
                derived_from: &derived_from,
                ordered: input
                    .get("ordered")
                    .is_some_and(|v| v.as_bool().expect("ordered")),
                canonical_key: input.get("canonical_key").map(id_of),
                split_json: input
                    .get("split_json")
                    .is_none_or(|v| v.as_bool().expect("split_json")),
            };
            let prepared = prepare_node(&node_input)?;
            let node_object = prepared.objects.last().expect("node object");
            let mut expected = json!({
                "id": prepared.id.to_hex(),
                "body_hex": to_hex(&node_object.body),
                "refs": node_object.refs.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
                "objects": prepared.objects.iter().map(describe).collect::<Vec<_>>(),
            });
            // What reading the Node's content returns.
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
            if let Some(bytes) = read_payload(&prepared.id, &prepared.node, &mut fetch)? {
                let mut read = json!({
                    "len": bytes.len(),
                    "blake3": blake3::hash(&bytes).to_hex().to_string(),
                });
                if bytes.len() <= INLINE_BODY_LIMIT {
                    read["hex"] = json!(to_hex(&bytes));
                }
                expected["read_back"] = read;
            }
            expected
        }
        "commit" => {
            let paths = input
                .get("paths")
                .map(|v| {
                    v.as_array()
                        .expect("paths")
                        .iter()
                        .map(|e| {
                            let path = e[0].as_str().expect("path").to_owned();
                            let target = if e[1].is_null() {
                                None
                            } else {
                                Some(id_of(&e[1]))
                            };
                            (path, target)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let text = |key: &str| input.get(key).map(|v| v.as_str().expect("text").to_owned());
            let commit = Commit {
                parents: ids_of(input.get("parents")),
                adds: ids_of(input.get("adds")),
                retracts: ids_of(input.get("retracts")),
                paths,
                author: text("author").expect("author"),
                message: text("message"),
                created_at: input["created_at"].as_u64().expect("created_at"),
                generation: input["generation"].as_u64().expect("generation"),
                idempotency_key: text("idempotency_key"),
            };
            let body = commit.encode()?;
            json!({ "id": object_id(ObjectType::Commit, &body).to_hex(), "body_hex": to_hex(&body) })
        }
        other => panic!("unknown vector kind {other}"),
    })
}
