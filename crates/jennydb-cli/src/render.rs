//! JSON shapes shared by every command (and, later, the MCP server).

use base64::Engine;
use jennydb_core::ObjectId;
use std::collections::HashMap;

use jennydb_store::{Attestation, CommitInfo, Impact, NodeInfo, RefInfo};
use serde_json::{Value, json};

/// Milliseconds since the Unix epoch as an RFC 3339 UTC timestamp.
pub fn rfc3339(ms: i64) -> String {
    let (secs, millis) = (ms.div_euclid(1000), ms.rem_euclid(1000));
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    if millis == 0 {
        format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
    }
}

pub fn id(id: &ObjectId) -> Value {
    Value::String(id.to_hex())
}

pub fn opt_id(id: Option<&ObjectId>) -> Value {
    id.map_or(Value::Null, |i| Value::String(i.to_hex()))
}

pub fn node(n: &NodeInfo) -> Value {
    json!({
        "id": n.id.to_hex(),
        "short_id": n.id.short(),
        "kind": n.kind,
        "content_type": n.content_type,
        "size": n.size,
        "attrs": serde_json::from_str::<Value>(&n.attrs).unwrap_or_else(|_| json!({})),
        "derived_from": n.derived_from.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
        "canonical_key": n.canonical_key.map(|k| k.to_hex()),
        "preview": n.preview,
        "created_at": rfc3339(n.created_at_ms),
    })
}

pub fn commit(c: &CommitInfo) -> Value {
    json!({
        "id": c.id.to_hex(),
        "short_id": c.id.short(),
        "parents": c.parents.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
        "author": c.author,
        "message": c.message,
        "generation": c.generation,
        "created_at": rfc3339(c.created_at_ms as i64),
    })
}

pub fn reference(r: &RefInfo) -> Value {
    json!({
        "name": r.name,
        "commit_id": r.commit_id.to_hex(),
        "kind": r.kind,
        "protected": r.protected,
        "owner": r.owner,
        "expires_at": r.expires_at_ms.map(rfc3339),
        "updated_at": rfc3339(r.updated_at_ms),
    })
}

pub fn attestation(a: &Attestation) -> Value {
    let mut value = json!({
        "agent": a.agent,
        "model": a.model,
        "session": a.session,
        "db_user": a.db_user,
        "commit": a.commit_id.to_hex(),
        "at": rfc3339(a.at_ms),
    });
    // SPEC A.16: who the database role is, when an admin has said so.
    if let Some((name, kind, responsible)) = &a.principal {
        value["db_user_is"] = json!({ "name": name, "kind": kind, "responsible": responsible });
    }
    value
}

/// A link's own fields, for listings (SPEC A.15).
pub fn link(l: &jennydb_core::Link) -> Value {
    json!({
        "relation": l.relation,
        "from": l.from.to_hex(),
        "to": l.to.to_hex(),
    })
}

/// What depends on a fact (SPEC A.15): the derived facts and the links apart, each with
/// who wrote it and, when the hooks recorded it, the run. `preview` shortens previews.
pub fn impact(
    impact: &Impact,
    reference: &str,
    attestations: &[Attestation],
    runs: &HashMap<String, String>,
    preview: impl Fn(&str) -> String,
) -> Value {
    let written_by = |id: &ObjectId| -> Vec<Value> {
        attestations
            .iter()
            .filter(|a| a.node_id == *id)
            .map(|a| {
                let mut value = attestation(a);
                if let Some(run) = runs.get(&a.agent) {
                    value["run"] = json!(run);
                }
                value
            })
            .collect()
    };
    let brief = |n: &NodeInfo| {
        json!({
            "id": n.id.to_hex(),
            "short_id": n.id.short(),
            "kind": n.kind,
            "preview": n.preview.as_deref().map(&preview),
        })
    };
    let mut dependents = Vec::new();
    let mut links = Vec::new();
    for item in &impact.items {
        let mut value = brief(&item.info);
        value["depth"] = json!(item.depth);
        value["on_ref"] = json!(item.on_ref);
        value["replaced"] = json!(item.replaced);
        value["written_by"] = Value::Array(written_by(&item.info.id));
        match &item.link {
            Some(l) => {
                let fields = link(l);
                for key in ["relation", "from", "to"] {
                    value[key] = fields[key].clone();
                }
                value["note"] = value["preview"].take();
                value.as_object_mut().map(|o| o.remove("preview"));
                links.push(value);
            }
            None => dependents.push(value),
        }
    }
    let mut node = brief(&impact.node);
    node["written_by"] = Value::Array(written_by(&impact.node.id));
    json!({
        "node": node,
        "ref": reference,
        "dependents": dependents,
        "links": links,
        "total": impact.total,
        "truncated": (impact.items.len() as u64) < impact.total,
    })
}

/// Content for JSON output: text as a string, anything else as `{"base64": "..."}`.
pub fn content(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => Value::String(text.to_owned()),
        Err(_) => json!({ "base64": base64::engine::general_purpose::STANDARD.encode(bytes) }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_765_152_000_000), "2025-12-08T00:00:00Z");
        assert_eq!(rfc3339(1_796_688_000_123), "2026-12-08T00:00:00.123Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(rfc3339(253_402_300_799_000), "9999-12-31T23:59:59Z");
    }

    #[test]
    fn content_is_text_or_base64() {
        assert_eq!(content(b"hello"), json!("hello"));
        assert_eq!(content(&[0xff, 0x00]), json!({ "base64": "/wA=" }));
    }
}
