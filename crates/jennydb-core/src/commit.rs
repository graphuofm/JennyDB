//! Commit bodies (SPEC 4.6).
//!
//! | key | field           | type                          |
//! |-----|-----------------|-------------------------------|
//! | 0   | parents         | [bytes(32)]                   |
//! | 1   | adds            | [bytes(32)]                   |
//! | 2   | retracts        | [bytes(32)]                   |
//! | 3   | paths           | [[text, bytes(32) or null]]   |
//! | 4   | author          | text                          |
//! | 5   | message         | text                          |
//! | 6   | created_at      | uint (Unix milliseconds)      |
//! | 7   | generation      | uint                          |
//! | 8   | idempotency_key | text                          |

use crate::cbor::{self, CborError, Fields, Value};
use crate::error::Error;
use crate::id::{ObjectId, ObjectType, object_id};
use crate::text;

/// Most adds plus retracts in one commit. Larger changes are split by the SDK.
pub const MAX_CHANGES: usize = 100_000;
/// The author of the root commit.
pub const ROOT_AUTHOR: &str = "jennydb";
/// SPEC-GAP: bounds the spec does not give, so that every valid Commit fits the query
/// tables. Parents are numbered in a smallint column; generation is a bigint; the
/// timestamp must fit `timestamptz` (this bound is also the largest time a JavaScript
/// `Date` can hold: 100,000,000 days after the epoch).
pub const MAX_PARENTS: usize = 32767;
pub const MAX_GENERATION: u64 = i64::MAX as u64;
pub const MAX_CREATED_AT_MS: u64 = 8_640_000_000_000_000;

/// A Commit: one version change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// Empty for the root commit. The first parent is the previous head of the branch;
    /// the others are in ascending byte order.
    pub parents: Vec<ObjectId>,
    pub adds: Vec<ObjectId>,
    pub retracts: Vec<ObjectId>,
    /// Named-entry changes. `None` deletes the path.
    pub paths: Vec<(String, Option<ObjectId>)>,
    pub author: String,
    pub message: Option<String>,
    /// Unix milliseconds.
    pub created_at: u64,
    /// 0 for the root commit, otherwise the largest parent generation plus one.
    pub generation: u64,
    pub idempotency_key: Option<String>,
}

impl Commit {
    /// The root commit: no parents, no content, author `jennydb`, time 0. Its id is the
    /// same in every JennyDB instance (SPEC 5.3).
    pub fn root() -> Commit {
        Commit {
            parents: Vec::new(),
            adds: Vec::new(),
            retracts: Vec::new(),
            paths: Vec::new(),
            author: ROOT_AUTHOR.to_owned(),
            message: None,
            created_at: 0,
            generation: 0,
            idempotency_key: None,
        }
    }

    /// Validates the Commit and brings every field into its canonical form: parents
    /// after the first, adds and retracts are sorted; adds and retracts are
    /// de-duplicated; paths are normalized and sorted by their UTF-8 bytes.
    pub fn canonical(mut self) -> Result<Commit, Error> {
        if self.parents.len() > 1 {
            self.parents[1..].sort_unstable();
        }
        let mut seen = self.parents.clone();
        seen.sort_unstable();
        if seen.windows(2).any(|w| w[0] == w[1]) {
            return Err(Error::invalid_argument(
                "parents",
                "the same parent appears twice",
            ));
        }
        if self.parents.len() > MAX_PARENTS {
            return Err(Error::invalid_argument(
                "parents",
                format!("at most {MAX_PARENTS} parents"),
            ));
        }
        if self.generation > MAX_GENERATION {
            return Err(Error::invalid_argument(
                "generation",
                "does not fit a 64-bit signed integer",
            ));
        }
        if self.created_at > MAX_CREATED_AT_MS {
            return Err(Error::invalid_argument(
                "created_at",
                "is too far in the future",
            ));
        }
        // SPEC-GAP: the generation of a commit cannot be checked against its parents
        // here (no IO), but "zero exactly for the root" can.
        if self.parents.is_empty() != (self.generation == 0) {
            return Err(Error::invalid_argument(
                "generation",
                "must be 0 for a root commit and at least 1 otherwise",
            ));
        }

        for list in [&mut self.adds, &mut self.retracts] {
            list.sort_unstable();
            list.dedup();
        }
        if self.adds.len() + self.retracts.len() > MAX_CHANGES {
            return Err(Error::invalid_argument(
                "adds",
                format!("a commit holds at most {MAX_CHANGES} adds plus retracts"),
            ));
        }
        // SPEC-GAP: a commit that adds and withdraws the same Node says nothing; it is
        // refused rather than given a meaning. Both lists are sorted here.
        let (mut a, mut r) = (self.adds.iter().peekable(), self.retracts.iter().peekable());
        while let (Some(x), Some(y)) = (a.peek(), r.peek()) {
            match x.cmp(y) {
                std::cmp::Ordering::Less => drop(a.next()),
                std::cmp::Ordering::Greater => drop(r.next()),
                std::cmp::Ordering::Equal => {
                    return Err(Error::invalid_argument(
                        "retracts",
                        "the same node is both added and retracted in one commit",
                    ));
                }
            }
        }

        for (path, _) in &mut self.paths {
            *path = text::canonical_path(path)?;
        }
        self.paths
            .sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        // SPEC-GAP: one commit changes a path at most once.
        if self.paths.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(Error::invalid_argument(
                "paths",
                "the same path is changed twice",
            ));
        }

        self.author = text::canonical_text("author", &self.author, 1, text::MAX_AUTHOR_CHARS)?;
        // SPEC-GAP: an empty message is treated as no message, so both spell one commit.
        self.message = match self.message.as_deref() {
            None | Some("") => None,
            Some(m) => Some(text::canonical_text(
                "message",
                m,
                1,
                text::MAX_MESSAGE_CHARS,
            )?),
        };
        if let Some(key) = &self.idempotency_key {
            self.idempotency_key = Some(text::canonical_text(
                "idempotency_key",
                key,
                1,
                text::MAX_IDEMPOTENCY_KEY_CHARS,
            )?);
        }
        Ok(self)
    }

    /// Encodes the Commit body (canonical CBOR).
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let c = self.clone().canonical()?;
        let mut map = vec![(0, Value::ids(&c.parents))];
        if !c.adds.is_empty() {
            map.push((1, Value::ids(&c.adds)));
        }
        if !c.retracts.is_empty() {
            map.push((2, Value::ids(&c.retracts)));
        }
        if !c.paths.is_empty() {
            let paths = c
                .paths
                .into_iter()
                .map(|(path, node)| {
                    let target = node.map_or(Value::Null, |id| Value::id(&id));
                    Value::Array(vec![Value::Text(path), target])
                })
                .collect();
            map.push((3, Value::Array(paths)));
        }
        map.push((4, Value::Text(c.author)));
        if let Some(message) = c.message {
            map.push((5, Value::Text(message)));
        }
        map.push((6, Value::Uint(c.created_at)));
        map.push((7, Value::Uint(c.generation)));
        if let Some(key) = c.idempotency_key {
            map.push((8, Value::Text(key)));
        }
        Ok(cbor::encode_map(&map))
    }

    /// The Commit's id.
    pub fn id(&self) -> Result<ObjectId, Error> {
        Ok(object_id(ObjectType::Commit, &self.encode()?))
    }

    /// Decodes a Commit body. Anything that is not exactly what [`Commit::encode`] would
    /// produce is rejected with `CORRUPT_OBJECT`.
    pub fn decode(body: &[u8]) -> Result<Commit, Error> {
        let corrupt = |detail: String| Error::corrupt(&object_id(ObjectType::Commit, body), detail);
        let commit = Self::parse(body).map_err(|e| corrupt(e.0))?;
        match commit.encode() {
            Ok(again) if again == body => Ok(commit),
            Ok(_) => Err(corrupt("not the canonical encoding".to_owned())),
            Err(e) => Err(corrupt(e.message)),
        }
    }

    fn parse(body: &[u8]) -> Result<Commit, CborError> {
        let mut f = Fields::new(cbor::decode_map(body)?);
        let parents = f.require(0, "parents")?.into_ids("parent")?;
        let adds = f
            .take(1)
            .map(|v| v.into_ids("add"))
            .transpose()?
            .unwrap_or_default();
        let retracts = f
            .take(2)
            .map(|v| v.into_ids("retract"))
            .transpose()?
            .unwrap_or_default();
        let mut paths = Vec::new();
        if let Some(value) = f.take(3) {
            for entry in value.into_array("paths")? {
                let mut pair = entry.into_array("path entry")?.into_iter();
                let (Some(path), Some(target), None) = (pair.next(), pair.next(), pair.next())
                else {
                    return Err(CborError("path entry is not a [path, node] pair".into()));
                };
                let target = match target {
                    Value::Null => None,
                    other => Some(other.into_id("path target")?),
                };
                paths.push((path.into_text("path")?, target));
            }
        }
        let author = f.require(4, "author")?.into_text("author")?;
        let message = f.take(5).map(|v| v.into_text("message")).transpose()?;
        let created_at = f.require(6, "created_at")?.into_uint("created_at")?;
        let generation = f.require(7, "generation")?.into_uint("generation")?;
        let idempotency_key = f
            .take(8)
            .map(|v| v.into_text("idempotency_key"))
            .transpose()?;
        f.finish()?;
        Ok(Commit {
            parents,
            adds,
            retracts,
            paths,
            author,
            message,
            created_at,
            generation,
            idempotency_key,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::id::to_hex;

    fn id(n: u8) -> ObjectId {
        ObjectId::from_bytes([n; 32])
    }

    fn normal() -> Commit {
        Commit {
            parents: vec![id(9)],
            adds: vec![id(2), id(1), id(2)],
            retracts: vec![id(3)],
            paths: vec![("plan/current".into(), Some(id(1))), ("a".into(), None)],
            author: "agent-a17".into(),
            message: Some("prove lemma".into()),
            created_at: 1_765_152_000_000,
            generation: 5,
            idempotency_key: Some("k-1".into()),
        }
    }

    #[test]
    fn root_commit_bytes() {
        // {0: [], 4: "jennydb", 6: 0, 7: 0}
        let body = Commit::root().encode().unwrap();
        assert_eq!(to_hex(&body), "a4008004676a656e6e79646206000700");
        assert_eq!(Commit::decode(&body).unwrap(), Commit::root());
    }

    #[test]
    fn normal_commit_bytes() {
        let expected = [
            "a9",
            "00",
            "81",
            "5820",
            &"09".repeat(32),
            "01",
            "82",
            "5820",
            &"01".repeat(32),
            "5820",
            &"02".repeat(32),
            "02",
            "81",
            "5820",
            &"03".repeat(32),
            "03",
            "82",
            "82",
            "6161",
            "f6",
            "82",
            "6c",
            &to_hex(b"plan/current"),
            "5820",
            &"01".repeat(32),
            "04",
            "69",
            &to_hex(b"agent-a17"),
            "05",
            "6b",
            &to_hex(b"prove lemma"),
            "06",
            "1b",
            "0000019afb420800",
            "07",
            "05",
            "08",
            "63",
            &to_hex(b"k-1"),
        ]
        .concat();
        assert_eq!(
            1_765_152_000_000u64.to_be_bytes(),
            [0, 0, 0x01, 0x9a, 0xfb, 0x42, 0x08, 0x00]
        );
        assert_eq!(to_hex(&normal().encode().unwrap()), expected);
    }

    #[test]
    fn round_trip_gives_the_canonical_form() {
        let body = normal().encode().unwrap();
        let back = Commit::decode(&body).unwrap();
        assert_eq!(back, normal().canonical().unwrap());
        assert_eq!(back.adds, vec![id(1), id(2)]);
        assert_eq!(back.paths[0].0, "a");
        assert_eq!(back.encode().unwrap(), body);
    }

    #[test]
    fn first_parent_stays_first_and_the_rest_are_sorted() {
        let c = Commit {
            parents: vec![id(5), id(9), id(2)],
            ..normal()
        }
        .canonical()
        .unwrap();
        assert_eq!(c.parents, vec![id(5), id(2), id(9)]);
        let swapped = Commit {
            parents: vec![id(2), id(5)],
            ..normal()
        };
        let original = Commit {
            parents: vec![id(5), id(2)],
            ..normal()
        };
        assert_ne!(swapped.id().unwrap(), original.id().unwrap());
    }

    #[test]
    fn paths_sort_by_utf8_bytes() {
        let c = Commit {
            paths: vec![
                ("b".into(), None),
                ("\u{10000}".into(), None),
                ("\u{ff5e}".into(), None),
                ("a/b".into(), None),
                ("a".into(), None),
                ("a-b".into(), None),
            ],
            ..normal()
        }
        .canonical()
        .unwrap();
        let order: Vec<&str> = c.paths.iter().map(|p| p.0.as_str()).collect();
        // '-' (0x2d) sorts before '/' (0x2f); U+FF5E (ef bd 9e) before U+10000 (f0 ...).
        assert_eq!(order, ["a", "a-b", "a/b", "b", "\u{ff5e}", "\u{10000}"]);
    }

    #[test]
    fn text_is_nfc_normalized() {
        let decomposed = Commit {
            author: "Zoe\u{308}".into(),
            message: Some("re\u{301}sume\u{301}".into()),
            paths: vec![("plan/cafe\u{301}".into(), None)],
            idempotency_key: Some("cle\u{301}".into()),
            ..normal()
        };
        let composed = Commit {
            author: "Zo\u{eb}".into(),
            message: Some("r\u{e9}sum\u{e9}".into()),
            paths: vec![("plan/caf\u{e9}".into(), None)],
            idempotency_key: Some("cl\u{e9}".into()),
            ..normal()
        };
        assert_eq!(decomposed.encode().unwrap(), composed.encode().unwrap());
    }

    #[test]
    fn empty_message_is_no_message() {
        let a = Commit {
            message: Some(String::new()),
            ..normal()
        };
        let b = Commit {
            message: None,
            ..normal()
        };
        assert_eq!(a.id().unwrap(), b.id().unwrap());
    }

    #[test]
    fn invalid_commits() {
        let cases: Vec<(&str, Commit, ErrorCode)> = vec![
            (
                "duplicate parent",
                Commit {
                    parents: vec![id(1), id(2), id(1)],
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "root with generation",
                Commit {
                    generation: 1,
                    ..Commit::root()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "non-root with generation 0",
                Commit {
                    generation: 0,
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "empty author",
                Commit {
                    author: "".into(),
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "long author",
                Commit {
                    author: "a".repeat(129),
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "long message",
                Commit {
                    message: Some("m".repeat(4097)),
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "empty key",
                Commit {
                    idempotency_key: Some("".into()),
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "long key",
                Commit {
                    idempotency_key: Some("k".repeat(129)),
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "node added and retracted",
                Commit {
                    retracts: vec![id(2)],
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "generation too large",
                Commit {
                    generation: MAX_GENERATION + 1,
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "created_at too large",
                Commit {
                    created_at: MAX_CREATED_AT_MS + 1,
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "NUL in author",
                Commit {
                    author: "a\0b".into(),
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "NUL in message",
                Commit {
                    message: Some("m\0".into()),
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "NUL in key",
                Commit {
                    idempotency_key: Some("\0".into()),
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "bad path",
                Commit {
                    paths: vec![("/x".into(), None)],
                    ..normal()
                },
                ErrorCode::InvalidPath,
            ),
            (
                "duplicate path",
                Commit {
                    paths: vec![("x".into(), None), ("x".into(), Some(id(1)))],
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
            (
                "paths equal after NFC",
                Commit {
                    paths: vec![("e\u{301}".into(), None), ("\u{e9}".into(), None)],
                    ..normal()
                },
                ErrorCode::InvalidArgument,
            ),
        ];
        for (name, commit, code) in cases {
            assert_eq!(commit.encode().expect_err(name).code, code, "{name}");
        }
        assert!(
            Commit {
                message: Some("m".repeat(4096)),
                ..normal()
            }
            .encode()
            .is_ok()
        );
        assert!(
            Commit {
                author: "名".repeat(128),
                ..normal()
            }
            .encode()
            .is_ok()
        );
    }

    #[test]
    fn change_limit() {
        let ids = |from: u32, n: u32| -> Vec<ObjectId> {
            (from..from + n)
                .map(|i| {
                    let mut b = [0u8; 32];
                    b[..4].copy_from_slice(&i.to_be_bytes());
                    ObjectId::from_bytes(b)
                })
                .collect()
        };
        let at_limit = Commit {
            adds: ids(0, 60_000),
            retracts: ids(60_000, 40_000),
            ..normal()
        };
        let body = at_limit.encode().unwrap();
        assert_eq!(Commit::decode(&body).unwrap().adds.len(), 60_000);
        let over = Commit {
            adds: ids(0, 60_000),
            retracts: ids(60_000, 40_001),
            ..normal()
        };
        assert_eq!(over.encode().unwrap_err().code, ErrorCode::InvalidArgument);
    }

    #[test]
    fn decode_rejects_non_canonical_bodies() {
        let text = |s: &str| Value::Text(s.into());
        let base = |extra: Vec<(u64, Value)>| -> Vec<(u64, Value)> {
            let mut map = vec![
                (0, Value::ids(&[id(9)])),
                (4, text("a")),
                (6, Value::Uint(1)),
                (7, Value::Uint(1)),
            ];
            map.extend(extra);
            map.sort_by_key(|e| e.0);
            map
        };
        assert!(Commit::decode(&cbor::encode_map(&base(vec![]))).is_ok());

        let path = |p: &str, v: Value| Value::Array(vec![text(p), v]);
        let cases: Vec<(&str, Vec<(u64, Value)>)> = vec![
            (
                "missing parents",
                vec![(4, text("a")), (6, Value::Uint(0)), (7, Value::Uint(0))],
            ),
            (
                "missing author",
                vec![
                    (0, Value::ids(&[])),
                    (6, Value::Uint(0)),
                    (7, Value::Uint(0)),
                ],
            ),
            (
                "missing created_at",
                vec![(0, Value::ids(&[])), (4, text("a")), (7, Value::Uint(0))],
            ),
            (
                "missing generation",
                vec![(0, Value::ids(&[])), (4, text("a")), (6, Value::Uint(0))],
            ),
            ("empty adds", base(vec![(1, Value::Array(vec![]))])),
            ("empty retracts", base(vec![(2, Value::Array(vec![]))])),
            ("empty paths", base(vec![(3, Value::Array(vec![]))])),
            (
                "unsorted adds",
                base(vec![(1, Value::ids(&[id(2), id(1)]))]),
            ),
            (
                "duplicate adds",
                base(vec![(1, Value::ids(&[id(1), id(1)]))]),
            ),
            (
                "unsorted retracts",
                base(vec![(2, Value::ids(&[id(2), id(1)]))]),
            ),
            (
                "unsorted paths",
                base(vec![(
                    3,
                    Value::Array(vec![path("b", Value::Null), path("a", Value::Null)]),
                )]),
            ),
            (
                "duplicate paths",
                base(vec![(
                    3,
                    Value::Array(vec![path("a", Value::Null), path("a", Value::Null)]),
                )]),
            ),
            (
                "invalid path",
                base(vec![(3, Value::Array(vec![path("a//b", Value::Null)]))]),
            ),
            (
                "path not NFC",
                base(vec![(3, Value::Array(vec![path("e\u{301}", Value::Null)]))]),
            ),
            (
                "path target of wrong type",
                base(vec![(3, Value::Array(vec![path("a", Value::Uint(0))]))]),
            ),
            (
                "path entry with one item",
                base(vec![(3, Value::Array(vec![Value::Array(vec![text("a")])]))]),
            ),
            ("empty message", base(vec![(5, text(""))])),
            ("message not NFC", base(vec![(5, text("e\u{301}"))])),
            ("empty idempotency key", base(vec![(8, text(""))])),
            ("null message", base(vec![(5, Value::Null)])),
            ("unknown field", base(vec![(9, Value::Uint(0))])),
            (
                "author not NFC",
                vec![
                    (0, Value::ids(&[id(9)])),
                    (4, text("e\u{301}")),
                    (6, Value::Uint(1)),
                    (7, Value::Uint(1)),
                ],
            ),
            (
                "root with generation 1",
                vec![
                    (0, Value::ids(&[])),
                    (4, text("a")),
                    (6, Value::Uint(0)),
                    (7, Value::Uint(1)),
                ],
            ),
            (
                "non-root with generation 0",
                vec![
                    (0, Value::ids(&[id(9)])),
                    (4, text("a")),
                    (6, Value::Uint(0)),
                    (7, Value::Uint(0)),
                ],
            ),
            (
                "later parents unsorted",
                vec![
                    (0, Value::ids(&[id(1), id(9), id(5)])),
                    (4, text("a")),
                    (6, Value::Uint(0)),
                    (7, Value::Uint(1)),
                ],
            ),
            (
                "duplicate parents",
                vec![
                    (0, Value::ids(&[id(1), id(1)])),
                    (4, text("a")),
                    (6, Value::Uint(0)),
                    (7, Value::Uint(1)),
                ],
            ),
        ];
        for (name, map) in cases {
            let body = cbor::encode_map(&map);
            let e = Commit::decode(&body).expect_err(name);
            assert_eq!(e.code, ErrorCode::CorruptObject, "{name}");
            assert!(
                e.hint
                    .contains(&object_id(ObjectType::Commit, &body).to_hex()),
                "{name}"
            );
        }
    }
}
