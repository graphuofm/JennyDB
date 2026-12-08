//! T2 property tests: encode/decode round trips for every object type, rejection of
//! non-canonical input, and NFC normalization.

use std::collections::BTreeMap;

use jennydb_core::cbor::{self, Value};
use jennydb_core::content::{Blob, ContentRef, ContentTag};
use jennydb_core::node::{DEFAULT_CONTENT_TYPE, JSON_CONTENT_TYPE};
use jennydb_core::text::nfc;
use jennydb_core::{Commit, ErrorCode, Node, ObjectId, Payload, PayloadEncoding};
use proptest::prelude::*;

// ---- strategies ---------------------------------------------------------------------

fn arb_id() -> impl Strategy<Value = ObjectId> {
    any::<[u8; 32]>().prop_map(ObjectId::from_bytes)
}

/// Text that mixes ASCII, CJK, precomposed letters and combining marks, so that many
/// samples are not in NFC.
fn arb_text(max: usize) -> impl Strategy<Value = String> {
    let chars = prop::sample::select(vec![
        'a',
        'e',
        'o',
        'Z',
        '7',
        ' ',
        '-',
        '\u{e9}',
        '\u{301}',
        '\u{308}',
        '\u{327}',
        '引',
        '理',
        '\u{1100}',
        '\u{1161}',
        '\u{ac00}',
        '\u{1f600}',
        '\u{212b}',
        '\u{3a9}',
    ]);
    prop::collection::vec(chars, 0..=max).prop_map(|v| v.into_iter().collect())
}

fn arb_json_value() -> impl Strategy<Value = serde_json::Value> {
    let leaf = prop_oneof![
        Just(serde_json::Value::Null),
        any::<bool>().prop_map(serde_json::Value::from),
        any::<i32>().prop_map(serde_json::Value::from),
        (-1.0e6f64..1.0e6).prop_map(serde_json::Value::from),
        arb_text(12).prop_map(serde_json::Value::from),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::from),
            prop::collection::vec((arb_text(6), inner), 0..4)
                .prop_map(|entries| serde_json::Value::Object(distinct_after_nfc(entries))),
        ]
    })
}

/// Keeps one entry per NFC-equivalence class of keys, with the key as generated (so
/// keys are often not in NFC). Keys that collide after NFC are invalid attrs and are
/// covered by unit tests.
fn distinct_after_nfc(
    entries: Vec<(String, serde_json::Value)>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut by_nfc_key: BTreeMap<String, (String, serde_json::Value)> = BTreeMap::new();
    for (k, v) in entries {
        by_nfc_key.entry(nfc(&k).into_owned()).or_insert((k, v));
    }
    by_nfc_key.into_values().collect()
}

/// Attrs as JSON text: an object whose keys stay distinct after NFC at every level.
fn arb_attrs() -> impl Strategy<Value = String> {
    prop::collection::vec((arb_text(6), arb_json_value()), 0..5)
        .prop_map(|entries| serde_json::to_string_pretty(&distinct_after_nfc(entries)).unwrap())
}

fn arb_payload() -> impl Strategy<Value = Payload> {
    let content = (
        prop_oneof![Just(ContentTag::Chunk), Just(ContentTag::Blob)],
        arb_id(),
    )
        .prop_map(|(tag, id)| ContentRef { tag, id });
    let content_type = prop_oneof![
        Just(None),
        Just(Some(DEFAULT_CONTENT_TYPE.to_owned())),
        Just(Some(JSON_CONTENT_TYPE.to_owned())),
        Just(Some("text/plain; charset=utf-8".to_owned())),
        "[a-z]{1,10}/[a-z0-9.+-]{1,20}".prop_map(Some),
    ];
    (content, content_type, any::<bool>()).prop_map(|(content, content_type, split)| {
        let json = content_type.as_deref() == Some(JSON_CONTENT_TYPE);
        let encoding = if split && json {
            PayloadEncoding::JsonSplit
        } else {
            PayloadEncoding::Raw
        };
        Payload {
            content,
            content_type,
            encoding,
        }
    })
}

fn arb_node() -> impl Strategy<Value = Node> {
    (
        "[a-z0-9_.-]{1,64}",
        prop::option::of(arb_payload()),
        prop::option::of(arb_attrs()),
        prop::collection::vec(arb_id(), 0..6),
        prop::option::of(arb_id()),
    )
        .prop_map(|(kind, payload, attrs, derived_from, canonical_key)| Node {
            kind,
            payload,
            attrs,
            derived_from,
            canonical_key,
        })
}

fn arb_path() -> impl Strategy<Value = String> {
    prop::collection::vec("[a-z0-9._e\u{301}\u{e9}名-]{1,6}", 1..4).prop_map(|segs| segs.join("/"))
}

fn arb_commit() -> impl Strategy<Value = Commit> {
    let parents = prop::collection::btree_set(arb_id(), 0..4).prop_flat_map(|set| {
        let v: Vec<ObjectId> = set.into_iter().collect();
        Just(v).prop_shuffle()
    });
    let paths =
        prop::collection::vec((arb_path(), prop::option::of(arb_id())), 0..6).prop_map(|entries| {
            let mut unique: BTreeMap<String, (String, Option<ObjectId>)> = BTreeMap::new();
            for (p, v) in entries {
                unique.entry(nfc(&p).into_owned()).or_insert((p, v));
            }
            unique.into_values().collect::<Vec<_>>()
        });
    (
        parents,
        prop::collection::vec(arb_id(), 0..12),
        prop::collection::vec(arb_id(), 0..6),
        paths,
        arb_text(40).prop_filter("author is 1-128 chars", |s| !s.is_empty()),
        prop::option::of(arb_text(60)),
        any::<u64>(),
        1u64..u64::MAX,
        prop::option::of(arb_text(20).prop_filter("key is not empty", |s| !s.is_empty())),
    )
        .prop_map(
            |(parents, adds, retracts, paths, author, message, created_at, generation, key)| {
                let generation = if parents.is_empty() { 0 } else { generation };
                let generation = generation.min(jennydb_core::commit::MAX_GENERATION);
                let created_at = created_at.min(jennydb_core::commit::MAX_CREATED_AT_MS);
                // A node is not added and retracted by the same commit.
                let retracts: Vec<ObjectId> =
                    retracts.into_iter().filter(|r| !adds.contains(r)).collect();
                Commit {
                    parents,
                    adds,
                    retracts,
                    paths,
                    author,
                    message,
                    created_at,
                    generation,
                    idempotency_key: key,
                }
            },
        )
}

fn arb_cbor_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        any::<u64>().prop_map(Value::Uint),
        prop_oneof![
            Just(0u64),
            Just(23),
            Just(24),
            Just(255),
            Just(256),
            Just(65535),
            Just(65536)
        ]
        .prop_map(Value::Uint),
        prop::collection::vec(any::<u8>(), 0..40).prop_map(Value::Bytes),
        arb_text(30).prop_map(Value::Text),
        Just(Value::Null),
    ];
    leaf.prop_recursive(3, 32, 5, |inner| {
        prop::collection::vec(inner, 0..5).prop_map(Value::Array)
    })
}

fn arb_cbor_map() -> impl Strategy<Value = Vec<(u64, Value)>> {
    arb_cbor_map_sized(0)
}

fn arb_cbor_map_sized(min: usize) -> impl Strategy<Value = Vec<(u64, Value)>> {
    prop::collection::btree_map(
        prop_oneof![0u64..30, any::<u64>()],
        arb_cbor_value(),
        min..8,
    )
    .prop_map(|m| m.into_iter().collect())
}

// ---- helpers --------------------------------------------------------------------------

fn to_ciborium(v: &Value) -> ciborium::Value {
    match v {
        Value::Uint(n) => ciborium::Value::Integer((*n).into()),
        Value::Bytes(b) => ciborium::Value::Bytes(b.clone()),
        Value::Text(s) => ciborium::Value::Text(s.clone()),
        Value::Array(items) => ciborium::Value::Array(items.iter().map(to_ciborium).collect()),
        Value::Null => ciborium::Value::Null,
    }
}

/// A deliberately sloppy encoder: the same data model, but each integer or length may
/// be written wider than necessary and each array or string may use the
/// indefinite-length form. `choices` drives the deviations; the return value says
/// whether any deviation was made.
struct Sloppy<'a> {
    choices: &'a [u8],
    next: usize,
    deviated: bool,
    out: Vec<u8>,
}

impl Sloppy<'_> {
    fn choice(&mut self) -> u8 {
        let c = self.choices.get(self.next).copied().unwrap_or(0);
        self.next += 1;
        c
    }

    fn head(&mut self, major: u8, n: u64) {
        let minimal = match n {
            0..=23 => 0,
            24..=0xff => 1,
            0x100..=0xffff => 2,
            0x1_0000..=0xffff_ffff => 3,
            _ => 4,
        };
        let bump = (self.choice() % 4) as usize; // 0 means canonical, three times in four
        let width = if bump == 1 {
            (minimal + 1 + (self.choice() as usize % 4)).min(4)
        } else {
            minimal
        };
        if width != minimal {
            self.deviated = true;
        }
        let m = major << 5;
        match width {
            0 => self.out.push(m | n as u8),
            1 => {
                self.out.push(m | 24);
                self.out.push(n as u8);
            }
            2 => {
                self.out.push(m | 25);
                self.out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            3 => {
                self.out.push(m | 26);
                self.out.extend_from_slice(&(n as u32).to_be_bytes());
            }
            _ => {
                self.out.push(m | 27);
                self.out.extend_from_slice(&n.to_be_bytes());
            }
        }
    }

    fn indefinite(&mut self) -> bool {
        let yes = self.choice() % 8 == 7;
        // Written as a branch, not `self.deviated |= yes`: rustc 1.92 to 1.95 miscompile
        // that form at opt-level 2 and above (a MIR jump-threading bug), which made
        // these tests fail in release builds only.
        if yes {
            self.deviated = true;
        }
        yes
    }

    fn value(&mut self, v: &Value) {
        match v {
            Value::Uint(n) => self.head(0, *n),
            Value::Bytes(b) => {
                if self.indefinite() {
                    self.out.push(0x5f);
                    self.head(2, b.len() as u64);
                    self.out.extend_from_slice(b);
                    self.out.push(0xff);
                } else {
                    self.head(2, b.len() as u64);
                    self.out.extend_from_slice(b);
                }
            }
            Value::Text(s) => {
                if self.indefinite() {
                    self.out.push(0x7f);
                    self.head(3, s.len() as u64);
                    self.out.extend_from_slice(s.as_bytes());
                    self.out.push(0xff);
                } else {
                    self.head(3, s.len() as u64);
                    self.out.extend_from_slice(s.as_bytes());
                }
            }
            Value::Array(items) => {
                let indefinite = self.indefinite();
                if indefinite {
                    self.out.push(0x9f);
                } else {
                    self.head(4, items.len() as u64);
                }
                for item in items {
                    self.value(item);
                }
                if indefinite {
                    self.out.push(0xff);
                }
            }
            Value::Null => self.out.push(0xf6),
        }
    }

    fn map(mut self, entries: &[(u64, Value)]) -> (Vec<u8>, bool) {
        let indefinite = self.indefinite();
        if indefinite {
            self.out.push(0xbf);
        } else {
            self.head(5, entries.len() as u64);
        }
        for (k, v) in entries {
            self.head(0, *k);
            self.value(v);
        }
        if indefinite {
            self.out.push(0xff);
        }
        (self.out, self.deviated)
    }
}

fn sloppy_encode(entries: &[(u64, Value)], choices: &[u8]) -> (Vec<u8>, bool) {
    Sloppy {
        choices,
        next: 0,
        deviated: false,
        out: Vec::new(),
    }
    .map(entries)
}

// ---- properties -------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn node_round_trip(node in arb_node()) {
        let body = node.encode().unwrap();
        let back = Node::decode(&body).unwrap();
        prop_assert_eq!(&back, &node.clone().canonical().unwrap());
        prop_assert_eq!(back.encode().unwrap(), body);
        prop_assert_eq!(back.id().unwrap(), node.id().unwrap());
        // Canonicalization is idempotent.
        prop_assert_eq!(back.clone().canonical().unwrap(), back);
    }

    #[test]
    fn commit_round_trip(commit in arb_commit()) {
        let body = commit.encode().unwrap();
        let back = Commit::decode(&body).unwrap();
        prop_assert_eq!(&back, &commit.clone().canonical().unwrap());
        prop_assert_eq!(back.encode().unwrap(), body);
        prop_assert_eq!(back.id().unwrap(), commit.id().unwrap());
        prop_assert_eq!(back.clone().canonical().unwrap(), back);
    }

    #[test]
    fn commit_id_ignores_input_order(commit in arb_commit(), seed in any::<u64>()) {
        // Shuffling adds, retracts, paths and the later parents does not change the id.
        let mut shuffled = commit.clone();
        let rot = |len: usize| if len == 0 { 0 } else { (seed as usize) % len };
        let n = rot(shuffled.adds.len());
        shuffled.adds.rotate_left(n);
        let n = rot(shuffled.retracts.len());
        shuffled.retracts.rotate_left(n);
        let n = rot(shuffled.paths.len());
        shuffled.paths.rotate_left(n);
        if shuffled.parents.len() > 2 {
            shuffled.parents[1..].reverse();
        }
        let first = shuffled.adds.first().copied();
        shuffled.adds.extend(first); // a duplicate add changes nothing
        prop_assert_eq!(shuffled.id().unwrap(), commit.id().unwrap());
    }

    #[test]
    fn blob_round_trip(chunks in prop::collection::vec(arb_id(), 2..40), fraction in 0.0f64..1.0) {
        // Any length these chunks could add up to: more than one chunk's worth, more
        // than (n - 1) minimum-size chunks, at most n full chunks.
        let n = chunks.len() as u64;
        let low = (65536).max((n - 1) * 4096) + 1;
        let high = n * 65536;
        let total_len = low + ((high - low) as f64 * fraction) as u64;
        let blob = Blob { total_len, chunks };
        let body = blob.encode().unwrap();
        prop_assert_eq!(Blob::decode(&body).unwrap(), blob);
    }

    #[test]
    fn encoder_agrees_with_ciborium(map in arb_cbor_map()) {
        let mine = cbor::encode_map(&map);
        let reference = ciborium::Value::Map(
            map.iter().map(|(k, v)| (ciborium::Value::Integer((*k).into()), to_ciborium(v))).collect(),
        );
        let mut theirs = Vec::new();
        ciborium::ser::into_writer(&reference, &mut theirs).unwrap();
        prop_assert_eq!(&mine, &theirs);
        prop_assert_eq!(cbor::decode_map(&mine).unwrap(), map);
    }

    #[test]
    fn non_shortest_and_indefinite_forms_are_rejected(
        map in arb_cbor_map(),
        choices in prop::collection::vec(any::<u8>(), 0..400),
    ) {
        let (bytes, deviated) = sloppy_encode(&map, &choices);
        if deviated {
            prop_assert!(cbor::decode_map(&bytes).is_err());
        } else {
            prop_assert_eq!(&bytes, &cbor::encode_map(&map));
            prop_assert_eq!(cbor::decode_map(&bytes).unwrap(), map);
        }
    }

    #[test]
    fn non_canonical_object_bodies_are_rejected(
        commit in arb_commit(),
        node in arb_node(),
        choices in prop::collection::vec(any::<u8>(), 1..400),
    ) {
        for (body, is_commit) in [(commit.encode().unwrap(), true), (node.encode().unwrap(), false)] {
            let map = cbor::decode_map(&body).unwrap();
            let (bytes, deviated) = sloppy_encode(&map, &choices);
            let result = if is_commit {
                Commit::decode(&bytes).map(|_| ())
            } else {
                Node::decode(&bytes).map(|_| ())
            };
            if deviated {
                prop_assert_eq!(result.unwrap_err().code, ErrorCode::CorruptObject);
            } else {
                prop_assert!(result.is_ok());
            }
        }
    }

    #[test]
    fn unsorted_or_duplicated_map_keys_are_rejected(map in arb_cbor_map_sized(2), i in any::<prop::sample::Index>(), dup in any::<bool>()) {
        let i = i.index(map.len() - 1);
        let mut entries = map.clone();
        if dup {
            entries[i + 1].0 = entries[i].0;
        } else {
            entries.swap(i, i + 1);
        }
        // Encode by hand: the real encoder refuses unsorted keys.
        let reference = ciborium::Value::Map(
            entries.iter().map(|(k, v)| (ciborium::Value::Integer((*k).into()), to_ciborium(v))).collect(),
        );
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&reference, &mut bytes).unwrap();
        prop_assert!(cbor::decode_map(&bytes).is_err());
    }

    #[test]
    fn decoding_arbitrary_bytes_never_panics_and_only_accepts_canonical(
        bytes in prop::collection::vec(any::<u8>(), 0..200),
    ) {
        if let Ok(map) = cbor::decode_map(&bytes) {
            prop_assert_eq!(cbor::encode_map(&map), bytes.clone());
        }
        if let Ok(node) = Node::decode(&bytes) {
            prop_assert_eq!(node.encode().unwrap(), bytes.clone());
        }
        if let Ok(commit) = Commit::decode(&bytes) {
            prop_assert_eq!(commit.encode().unwrap(), bytes.clone());
        }
        if let Ok(blob) = Blob::decode(&bytes) {
            prop_assert_eq!(blob.encode().unwrap(), bytes.clone());
        }
    }

    #[test]
    fn damaged_bodies_are_rejected_or_still_canonical(
        commit in arb_commit(),
        node in arb_node(),
        at in any::<prop::sample::Index>(),
        flip in 1u8..=255,
        cut in any::<bool>(),
    ) {
        for (body, is_commit) in [(commit.encode().unwrap(), true), (node.encode().unwrap(), false)] {
            let mut damaged = body.clone();
            let i = at.index(damaged.len());
            if cut {
                damaged.truncate(i);
            } else {
                damaged[i] ^= flip;
            }
            if is_commit {
                if let Ok(c) = Commit::decode(&damaged) {
                    prop_assert_eq!(c.encode().unwrap(), damaged);
                }
            } else if let Ok(n) = Node::decode(&damaged) {
                prop_assert_eq!(n.encode().unwrap(), damaged);
            }
        }
    }

    #[test]
    fn text_fields_are_nfc_normalized(
        author in arb_text(30).prop_filter("not empty", |s| !s.is_empty()),
        message in arb_text(40),
        path in arb_path(),
    ) {
        let make = |author: &str, message: &str, path: &str| Commit {
            parents: vec![ObjectId::from_bytes([1; 32])],
            paths: vec![(path.to_owned(), None)],
            author: author.to_owned(),
            message: Some(message.to_owned()),
            generation: 1,
            ..Commit::root()
        };
        let raw = make(&author, &message, &path);
        let normalized = make(&nfc(&author), &nfc(&message), &nfc(&path));
        let body = raw.encode().unwrap();
        prop_assert_eq!(&body, &normalized.encode().unwrap());

        // Every text in the encoded body is in NFC.
        let decoded = Commit::decode(&body).unwrap();
        prop_assert_eq!(nfc(&decoded.author).into_owned(), decoded.author.clone());
        prop_assert_eq!(nfc(&decoded.paths[0].0).into_owned(), decoded.paths[0].0.clone());

        // A body that carries the un-normalized text is rejected.
        if nfc(&author) != author {
            let map = vec![
                (0, Value::ids(&[ObjectId::from_bytes([1; 32])])),
                (4, Value::Text(author.clone())),
                (6, Value::Uint(0)),
                (7, Value::Uint(1)),
            ];
            let e = Commit::decode(&cbor::encode_map(&map)).unwrap_err();
            prop_assert_eq!(e.code, ErrorCode::CorruptObject);
        }
    }

    #[test]
    fn attrs_nfc_and_layout_do_not_change_the_node_id(attrs in arb_attrs()) {
        let make = |attrs: String| Node {
            kind: "fact".into(),
            payload: None,
            attrs: Some(attrs),
            derived_from: vec![],
            canonical_key: None,
        };
        let value: serde_json::Value = serde_json::from_str(&attrs).unwrap();
        let compact = serde_json::to_string(&value).unwrap();
        let a = make(attrs).canonical().unwrap();
        let b = make(compact).canonical().unwrap();
        prop_assert_eq!(a.id().unwrap(), b.id().unwrap());
        if let Some(canonical) = &a.attrs {
            // The stored form is stable: canonicalizing it again changes nothing.
            let again = make(canonical.clone()).canonical().unwrap().attrs;
            prop_assert_eq!(again.as_ref(), Some(canonical));
            let parsed: serde_json::Value = serde_json::from_str(canonical).unwrap();
            prop_assert!(parsed.is_object());
        }
    }
}
