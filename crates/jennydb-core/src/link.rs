//! Links between Nodes (SPEC A.15).
//!
//! A link is an ordinary Node, so it needs nothing new in the byte format: its kind is
//! [`LINK_KIND`], its `derived_from` is exactly `[from, to]` in that order (written with
//! `ordered`), and its attrs are `{"relation": "<relation>"}`. An optional note is its
//! content. Being a Node, a link is versioned with its branch, merged, retracted,
//! attested and deduplicated like any other fact, and it keeps both ends alive through
//! garbage collection.
//!
//! SPEC-GAP: a Node of kind `link` that does not have this shape (written before links
//! existed, or by hand) is treated as an ordinary fact, not as a link.

use crate::error::Error;
use crate::id::ObjectId;
use crate::json::{self, Json};
use crate::prepare::{NodeInput, PreparedNode, prepare_node};

/// The kind of every link Node.
pub const LINK_KIND: &str = "link";
/// The attribute that holds a link's relation.
pub const RELATION_ATTR: &str = "relation";
/// Relations with an agreed meaning. Others are accepted.
pub const RELATIONS: [&str; 6] = [
    "supports",
    "contradicts",
    "supersedes",
    "refines",
    "duplicates",
    "cites",
];

/// A relation is 1–64 characters of `[a-z0-9_.-]`, like a kind.
pub fn check_relation(relation: &str) -> Result<(), Error> {
    let ok = (1..=64).contains(&relation.len())
        && relation
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(Error::invalid_argument(
            "relation",
            format_args!(
                "'{}' must be 1-64 characters of lowercase letters, digits, '.', '_' and '-', like \"{}\"",
                relation.chars().take(70).collect::<String>(),
                RELATIONS.join("\", \"")
            ),
        ))
    }
}

/// The Node for a link from `from` to `to`, with an optional note as text content.
pub fn prepare_link(
    from: ObjectId,
    to: ObjectId,
    relation: &str,
    note: Option<&str>,
) -> Result<PreparedNode, Error> {
    check_relation(relation)?;
    if from == to {
        return Err(Error::invalid_argument(
            "to",
            "is the same fact as from; a link joins two different facts",
        ));
    }
    let attrs = format!("{{\"{RELATION_ATTR}\":\"{relation}\"}}");
    let ends = [from, to];
    let note = note.filter(|n| !n.is_empty());
    prepare_node(&NodeInput {
        content: note.map(str::as_bytes),
        content_type: note.map(|_| "text/plain"),
        attrs: Some(&attrs),
        derived_from: &ends,
        ordered: true,
        ..NodeInput::new(LINK_KIND)
    })
}

/// A link read back: its relation and its two ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub relation: String,
    pub from: ObjectId,
    pub to: ObjectId,
}

impl Link {
    /// The link a Node stands for, given its kind, attrs (JSON text) and
    /// `derived_from`; `None` when it is not a link.
    pub fn of(kind: &str, attrs: &str, derived_from: &[ObjectId]) -> Option<Link> {
        if kind != LINK_KIND {
            return None;
        }
        let [from, to] = derived_from else {
            return None;
        };
        let Ok(Json::Object(fields)) = json::parse(attrs.as_bytes()) else {
            return None;
        };
        let relation = fields.iter().find_map(|(key, value)| match value {
            Json::String(text) if key == RELATION_ATTR => Some(text),
            _ => None,
        })?;
        check_relation(relation).ok()?;
        Some(Link {
            relation: relation.to_owned(),
            from: *from,
            to: *to,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_a_node_with_two_ordered_ends() {
        let (a, b) = (
            ObjectId::from_bytes([0xbb; 32]),
            ObjectId::from_bytes([0xaa; 32]),
        );
        let link = prepare_link(a, b, "contradicts", Some("see step 3")).unwrap();
        let back = prepare_link(b, a, "contradicts", Some("see step 3")).unwrap();
        // Direction matters: from bb to aa is not from aa to bb.
        assert_ne!(link.id, back.id);
        assert_eq!(link.node.derived_from, vec![a, b]);
        let read = Link::of(
            LINK_KIND,
            link.node.attrs.as_deref().unwrap(),
            &link.node.derived_from,
        )
        .unwrap();
        assert_eq!(
            read,
            Link {
                relation: "contradicts".into(),
                from: a,
                to: b
            }
        );
        // The same link written twice is the same Node.
        assert_eq!(
            prepare_link(a, b, "contradicts", Some("see step 3"))
                .unwrap()
                .id,
            link.id
        );
    }

    #[test]
    fn bad_links_are_refused() {
        let a = ObjectId::from_bytes([1; 32]);
        let b = ObjectId::from_bytes([2; 32]);
        assert!(prepare_link(a, a, "supports", None).is_err());
        for bad in ["", "Supports", "has space", &"x".repeat(65)] {
            assert!(prepare_link(a, b, bad, None).is_err(), "{bad}");
        }
        assert_eq!(
            Link::of("note", r#"{"relation":"supports"}"#, &[a, b]),
            None
        );
        assert_eq!(
            Link::of(LINK_KIND, r#"{"relation":"supports"}"#, &[a]),
            None
        );
        assert_eq!(Link::of(LINK_KIND, "{}", &[a, b]), None);
    }
}
