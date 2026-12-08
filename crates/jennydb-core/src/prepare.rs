//! `put_node` up to the point where the database is touched (SPEC 6.1), and the
//! matching read path.
//!
//! [`prepare_node`] turns caller input into a Node and the list of objects that must
//! exist for it. Nothing is written; the store flushes the objects later.

use crate::content::{ContentRef, ObjectSet, PendingObject, read_content, store_content};
use crate::error::Error;
use crate::id::{ObjectId, ObjectType, object_id};
use crate::node::{Node, Payload, PayloadEncoding};
use crate::split::{restore_json, split_json};
use crate::text;

/// Caller input for one Node.
#[derive(Debug, Clone)]
pub struct NodeInput<'a> {
    pub kind: &'a str,
    pub content: Option<&'a [u8]>,
    /// MIME type of `content`. Requires `content`.
    pub content_type: Option<&'a str>,
    /// A JSON object as text.
    pub attrs: Option<&'a str>,
    pub derived_from: &'a [ObjectId],
    /// Keep the order of `derived_from` as given. By default the list is sorted and
    /// de-duplicated.
    pub ordered: bool,
    pub canonical_key: Option<ObjectId>,
    /// Apply JSON structural splitting to `application/json` content. On by default.
    pub split_json: bool,
}

impl<'a> NodeInput<'a> {
    /// A Node of the given kind with nothing else set and the default options.
    pub fn new(kind: &'a str) -> Self {
        NodeInput {
            kind,
            content: None,
            content_type: None,
            attrs: None,
            derived_from: &[],
            ordered: false,
            canonical_key: None,
            split_json: true,
        }
    }
}

/// A Node that is ready to be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedNode {
    pub id: ObjectId,
    /// The Node in canonical form.
    pub node: Node,
    /// Length in bytes of what reading the Node's content returns, if it has content:
    /// the bytes passed in, or for split JSON the JCS form of the document. Depends only
    /// on the Node, not on how the caller formatted the input.
    pub payload_size: Option<u64>,
    /// Every object the Node needs, without duplicates, the Node itself last.
    pub objects: Vec<PendingObject>,
}

/// Builds the Node for `input` and every object it needs. Pure: no database access.
pub fn prepare_node(input: &NodeInput<'_>) -> Result<PreparedNode, Error> {
    text::validate_kind(input.kind)?;
    let content_type = input
        .content_type
        .map(text::canonical_content_type)
        .transpose()?;
    if input.content.is_none() && content_type.is_some() {
        // SPEC-GAP: a content type with nothing to describe is rejected, not dropped.
        return Err(Error::invalid_argument("content_type", "requires content"));
    }

    let mut objects = ObjectSet::new();
    let mut node_refs: Vec<ObjectId> = Vec::new();
    let mut payload_size = None;
    let payload = match input.content {
        None => None,
        Some(raw) => {
            // SPEC-GAP: "content_type is application/json" means its essence: parameters
            // such as "; charset=utf-8" and ASCII case are ignored.
            let is_json = content_type
                .as_deref()
                .is_some_and(text::is_json_content_type);
            let split = if input.split_json && is_json {
                split_json(raw, &mut objects)
            } else {
                None
            };
            let (content, encoding): (ContentRef, PayloadEncoding) = match &split {
                Some(s) => (
                    store_content(&s.content, &mut objects),
                    PayloadEncoding::JsonSplit,
                ),
                None => (store_content(raw, &mut objects), PayloadEncoding::Raw),
            };
            payload_size = Some(split.as_ref().map_or(raw.len() as u64, |s| s.restored_len));
            node_refs.push(content.id);
            // split.refs has no duplicates; only the content itself could repeat.
            let moved_out = split.iter().flat_map(|s| &s.refs).map(|r| r.id);
            node_refs.extend(moved_out.filter(|id| *id != content.id));
            Some(Payload {
                content,
                content_type,
                encoding,
            })
        }
    };

    let mut derived_from = input.derived_from.to_vec();
    if !input.ordered {
        derived_from.sort_unstable();
        derived_from.dedup();
    }

    let node = Node {
        kind: input.kind.to_owned(),
        payload,
        attrs: input.attrs.map(str::to_owned),
        derived_from,
        canonical_key: input.canonical_key,
    }
    .canonical()?;
    let body = node.encode()?;
    let id = object_id(ObjectType::Node, &body);
    objects.insert(PendingObject {
        id,
        object_type: ObjectType::Node,
        body,
        refs: node_refs,
    });

    Ok(PreparedNode {
        id,
        node,
        payload_size,
        objects: objects.into_vec(),
    })
}

/// Reads a Node's content. For split JSON this restores the moved-out strings and
/// returns the JCS form; otherwise it returns the stored bytes. `None` if the Node has
/// no payload. `fetch` returns the raw bytes of an object; every object is verified
/// against its id.
pub fn read_payload<F>(
    node_id: &ObjectId,
    node: &Node,
    fetch: &mut F,
) -> Result<Option<Vec<u8>>, Error>
where
    F: FnMut(ObjectType, &ObjectId) -> Result<Vec<u8>, Error>,
{
    let Some(payload) = &node.payload else {
        return Ok(None);
    };
    let content = read_content(&payload.content, fetch)?;
    Ok(Some(match payload.encoding {
        PayloadEncoding::Raw => content,
        PayloadEncoding::JsonSplit => restore_json(node_id, &content, fetch)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::ContentTag;
    use crate::error::ErrorCode;
    use std::collections::HashMap;

    fn id(n: u8) -> ObjectId {
        ObjectId::from_bytes([n; 32])
    }

    fn read(p: &PreparedNode) -> Option<Vec<u8>> {
        let map: HashMap<ObjectId, Vec<u8>> =
            p.objects.iter().map(|o| (o.id, o.body.clone())).collect();
        let mut fetch = |_: ObjectType, id: &ObjectId| {
            map.get(id)
                .cloned()
                .ok_or_else(|| Error::corrupt(id, "missing"))
        };
        let node = Node::decode(&map[&p.id]).unwrap();
        assert_eq!(node, p.node);
        read_payload(&p.id, &node, &mut fetch).unwrap()
    }

    #[test]
    fn node_without_content() {
        let p = prepare_node(&NodeInput::new("note")).unwrap();
        assert_eq!(p.objects.len(), 1);
        assert_eq!(p.objects[0].id, p.id);
        assert_eq!(p.objects[0].object_type, ObjectType::Node);
        assert!(p.objects[0].refs.is_empty());
        assert_eq!(p.payload_size, None);
        assert_eq!(read(&p), None);
    }

    #[test]
    fn plain_content_round_trips() {
        let input = NodeInput {
            content: Some(b"hello"),
            content_type: Some("text/plain"),
            ..NodeInput::new("note")
        };
        let p = prepare_node(&input).unwrap();
        assert_eq!(p.objects.len(), 2);
        let payload = p.node.payload.as_ref().unwrap();
        assert_eq!(payload.content.tag, ContentTag::Chunk);
        assert_eq!(payload.encoding, PayloadEncoding::Raw);
        assert_eq!(p.objects.last().unwrap().refs, vec![payload.content.id]);
        assert_eq!(read(&p).unwrap(), b"hello");
    }

    #[test]
    fn empty_content_is_not_the_same_as_no_content() {
        let empty = prepare_node(&NodeInput {
            content: Some(b""),
            ..NodeInput::new("note")
        })
        .unwrap();
        let none = prepare_node(&NodeInput::new("note")).unwrap();
        assert_ne!(empty.id, none.id);
        assert_eq!(read(&empty).unwrap(), b"");
    }

    #[test]
    fn same_input_same_id_and_identical_content_is_shared() {
        let a = NodeInput {
            content: Some(b"shared"),
            ..NodeInput::new("a")
        };
        let b = NodeInput {
            content: Some(b"shared"),
            ..NodeInput::new("b")
        };
        let (pa, pa2, pb) = (
            prepare_node(&a).unwrap(),
            prepare_node(&a).unwrap(),
            prepare_node(&b).unwrap(),
        );
        assert_eq!(pa, pa2);
        assert_ne!(pa.id, pb.id);
        assert_eq!(
            pa.objects[0].id, pb.objects[0].id,
            "the chunk is the same object"
        );
    }

    #[test]
    fn json_content_is_split_and_restored() {
        let long = "L".repeat(3000);
        let raw = format!("{{ \"tool\": \"search\",\n  \"output\": \"{long}\", \"n\": 2.0 }}");
        let input = NodeInput {
            content: Some(raw.as_bytes()),
            content_type: Some("application/json"),
            ..NodeInput::new("tool_call")
        };
        let p = prepare_node(&input).unwrap();
        let payload = p.node.payload.as_ref().unwrap();
        assert_eq!(payload.encoding, PayloadEncoding::JsonSplit);
        // The long string, the JCS document, and the node.
        assert_eq!(p.objects.len(), 3);
        let node_obj = p.objects.last().unwrap();
        assert_eq!(node_obj.refs.len(), 2);
        assert_eq!(node_obj.refs[0], payload.content.id);
        assert_eq!(
            node_obj.refs[1],
            object_id(ObjectType::Chunk, long.as_bytes())
        );
        // The size is that of the canonical form a read returns, not of the input.
        let canonical = format!(r#"{{"n":2,"output":"{long}","tool":"search"}}"#);
        assert_eq!(p.payload_size, Some(canonical.len() as u64));
        let restored = String::from_utf8(read(&p).unwrap()).unwrap();
        assert_eq!(
            restored,
            format!(r#"{{"n":2,"output":"{long}","tool":"search"}}"#)
        );
    }

    #[test]
    fn json_documents_that_differ_only_in_layout_are_one_node() {
        let make = |raw: &str| {
            prepare_node(&NodeInput {
                content: Some(raw.as_bytes()),
                content_type: Some("application/json"),
                ..NodeInput::new("fact")
            })
            .unwrap()
        };
        assert_eq!(
            make(r#"{"a":1,"b":[true]}"#).id,
            make("{\n  \"b\": [ true ],\n  \"a\": 1.0\n}").id
        );
    }

    #[test]
    fn splitting_can_be_turned_off_or_not_apply() {
        let raw = format!(r#"{{ "s": "{}" }}"#, "x".repeat(2000));
        let base = NodeInput {
            content: Some(raw.as_bytes()),
            ..NodeInput::new("fact")
        };
        let cases = [
            NodeInput {
                content_type: Some("application/json"),
                split_json: false,
                ..base.clone()
            },
            NodeInput {
                content_type: Some("text/plain"),
                ..base.clone()
            },
            NodeInput {
                content_type: Some("application/ld+json"),
                ..base.clone()
            },
            NodeInput {
                content_type: None,
                ..base.clone()
            },
        ];
        for input in cases {
            let p = prepare_node(&input).unwrap();
            assert_eq!(
                p.node.payload.as_ref().unwrap().encoding,
                PayloadEncoding::Raw
            );
            assert_eq!(p.objects.len(), 2);
            assert_eq!(
                read(&p).unwrap(),
                raw.as_bytes(),
                "bytes come back untouched"
            );
        }
    }

    #[test]
    fn json_content_types_with_parameters_are_split_too() {
        let raw = format!(r#"{{ "s": "{}" }}"#, "x".repeat(2000));
        for ct in ["application/json; charset=utf-8", "Application/JSON"] {
            let p = prepare_node(&NodeInput {
                content: Some(raw.as_bytes()),
                content_type: Some(ct),
                ..NodeInput::new("fact")
            })
            .unwrap();
            let payload = p.node.payload.as_ref().unwrap();
            assert_eq!(payload.encoding, PayloadEncoding::JsonSplit, "{ct}");
            assert_eq!(
                payload.content_type(),
                ct,
                "the content type is kept as written"
            );
            assert_eq!(p.objects.len(), 3);
        }
    }

    #[test]
    fn unsplittable_json_is_stored_as_raw_bytes() {
        for raw in [
            r#"{"broken": "#.to_owned(),
            format!(r#"{{"$jref":"x","s":"{}"}}"#, "x".repeat(2000)),
            format!(r#"{{"n":12345678901234567890,"s":"{}"}}"#, "x".repeat(2000)),
        ] {
            let p = prepare_node(&NodeInput {
                content: Some(raw.as_bytes()),
                content_type: Some("application/json"),
                ..NodeInput::new("fact")
            })
            .unwrap();
            let payload = p.node.payload.as_ref().unwrap();
            assert_eq!(payload.encoding, PayloadEncoding::Raw);
            assert_eq!(payload.content_type(), "application/json");
            assert_eq!(p.objects.len(), 2);
            assert_eq!(read(&p).unwrap(), raw.as_bytes());
        }
    }

    #[test]
    fn derived_from_is_sorted_and_deduplicated_by_default() {
        let sources = [id(3), id(1), id(3), id(2)];
        let sorted = prepare_node(&NodeInput {
            derived_from: &sources,
            ..NodeInput::new("x")
        })
        .unwrap();
        assert_eq!(sorted.node.derived_from, vec![id(1), id(2), id(3)]);
        let ordered = prepare_node(&NodeInput {
            derived_from: &sources,
            ordered: true,
            ..NodeInput::new("x")
        })
        .unwrap();
        assert_eq!(ordered.node.derived_from, sources.to_vec());
        assert_ne!(sorted.id, ordered.id);
        // derived_from is not an object reference: it goes to node_parents instead.
        assert!(sorted.objects.last().unwrap().refs.is_empty());
    }

    #[test]
    fn large_content_becomes_a_blob() {
        let mut data = vec![0u8; 300_000];
        blake3::Hasher::new()
            .update(b"big")
            .finalize_xof()
            .fill(&mut data);
        let p = prepare_node(&NodeInput {
            content: Some(&data),
            ..NodeInput::new("trace")
        })
        .unwrap();
        let payload = p.node.payload.as_ref().unwrap();
        assert_eq!(payload.content.tag, ContentTag::Blob);
        let blob = p
            .objects
            .iter()
            .find(|o| o.object_type == ObjectType::Blob)
            .unwrap();
        assert_eq!(blob.id, payload.content.id);
        assert!(blob.refs.len() >= 2);
        assert_eq!(read(&p).unwrap(), data);
    }

    #[test]
    fn invalid_input_uses_the_right_error_codes() {
        let e = prepare_node(&NodeInput::new("Bad Kind")).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        let e = prepare_node(&NodeInput {
            content_type: Some("text/plain"),
            ..NodeInput::new("x")
        })
        .unwrap_err();
        assert_eq!(
            (e.code, e.hint.as_str()),
            (
                ErrorCode::InvalidArgument,
                "Field content_type: requires content."
            )
        );
        let e = prepare_node(&NodeInput {
            attrs: Some("[1]"),
            ..NodeInput::new("x")
        })
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidAttrs);
    }
}
