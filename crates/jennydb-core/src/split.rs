//! JSON structural splitting (SPEC 4.4).
//!
//! Repeated content in agent traces mostly hides inside JSON string fields, where
//! byte-level chunking cannot find it. Splitting moves every long string value into its
//! own content object and leaves a small reference in its place:
//!
//! ```text
//! {"$jref": "<64 hex id>", "$len": <byte length>}
//! ```
//!
//! The remaining JSON is serialized with JCS. The id in `$jref` is a Chunk id when
//! `$len` is at most 65536 and a Blob id otherwise, exactly as in 4.3.
//!
//! SPEC-GAP: whenever a JSON document qualifies, it is stored in JCS form with
//! `payload_encoding = 1`, even if no string was long enough to be moved out. This
//! makes documents that differ only in whitespace or key order share one id.
//!
//! Reading returns the JCS form with the strings restored: the same JSON value, but not
//! the original whitespace or key order.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use crate::content::{ContentRef, ContentTag, ObjectSet, read_content, store_content};
use crate::error::Error;
use crate::id::{ObjectId, ObjectType};
use crate::json::{self, Json};

/// String values longer than this many UTF-8 bytes are moved out.
pub const SPLIT_THRESHOLD: usize = 1024;
pub const JREF_KEY: &str = "$jref";
pub const JLEN_KEY: &str = "$len";

/// The result of splitting a JSON document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitJson {
    /// The JCS-serialized document with long strings replaced by references.
    pub content: Vec<u8>,
    /// The strings that were moved out, without duplicates, in order of first use.
    pub refs: Vec<ContentRef>,
    /// Length in bytes of what reading this content back returns: the JCS form of the
    /// whole document, with the long strings in place.
    pub restored_len: u64,
}

/// Splits `raw` if it qualifies. Returns `None` when the content must be stored as it
/// is: it does not parse (strictly), some object has a `$jref` key, or some number
/// would lose precision in JCS. The moved-out strings are added to `objects`.
pub fn split_json(raw: &[u8], objects: &mut ObjectSet) -> Option<SplitJson> {
    let parsed = json::parse(raw).ok()?;
    if has_jref_key(&parsed) {
        return None;
    }
    // SPEC-GAP: a reference object is one level deeper than the string it replaces. A
    // long string that already sits at the deepest allowed level cannot be moved out
    // without making the stored document unreadable, so such a document is stored as it
    // is, like any other that does not qualify.
    if long_string_depth(&parsed, 0) >= json::MAX_DEPTH {
        return None;
    }
    // Without long strings the stored document is the restored one; otherwise the
    // restored length is taken from the document before anything is moved out.
    let restored_len = has_long_string(&parsed).then(|| parsed.to_jcs().len() as u64);
    let mut refs = RefList::default();
    let content = move_out(parsed, objects, &mut refs).to_jcs();
    Some(SplitJson {
        restored_len: restored_len.unwrap_or(content.len() as u64),
        content,
        refs: refs.list,
    })
}

/// References in order of first use, without duplicates.
#[derive(Default)]
struct RefList {
    list: Vec<ContentRef>,
    seen: HashSet<ContentRef>,
}

impl RefList {
    fn push(&mut self, r: ContentRef) {
        if self.seen.insert(r) {
            self.list.push(r);
        }
    }
}

/// The number of containers around the most deeply nested long string value, or 0.
fn long_string_depth(value: &Json, depth: usize) -> usize {
    match value {
        Json::String(s) if s.len() > SPLIT_THRESHOLD => depth,
        Json::Array(items) => items
            .iter()
            .map(|v| long_string_depth(v, depth + 1))
            .max()
            .unwrap_or(0),
        Json::Object(entries) => entries
            .iter()
            .map(|(_, v)| long_string_depth(v, depth + 1))
            .max()
            .unwrap_or(0),
        _ => 0,
    }
}

/// Whether any string value is long enough that the writer would have moved it out.
fn has_long_string(value: &Json) -> bool {
    match value {
        Json::String(s) => s.len() > SPLIT_THRESHOLD,
        Json::Array(items) => items.iter().any(has_long_string),
        Json::Object(entries) => entries.iter().any(|(_, v)| has_long_string(v)),
        _ => false,
    }
}

fn has_jref_key(value: &Json) -> bool {
    match value {
        Json::Array(items) => items.iter().any(has_jref_key),
        Json::Object(entries) => entries
            .iter()
            .any(|(k, v)| k == JREF_KEY || has_jref_key(v)),
        _ => false,
    }
}

fn move_out(value: Json, objects: &mut ObjectSet, refs: &mut RefList) -> Json {
    match value {
        Json::String(s) if s.len() > SPLIT_THRESHOLD => {
            let r = store_content(s.as_bytes(), objects);
            refs.push(r);
            // "$jref" sorts before "$len", so this is already in JCS order.
            Json::Object(vec![
                (JREF_KEY.to_owned(), Json::String(r.id.to_hex())),
                (JLEN_KEY.to_owned(), Json::Number(s.len() as f64)),
            ])
        }
        Json::Array(items) => Json::Array(
            items
                .into_iter()
                .map(|v| move_out(v, objects, refs))
                .collect(),
        ),
        Json::Object(entries) => Json::Object(
            entries
                .into_iter()
                .map(|(k, v)| (k, move_out(v, objects, refs)))
                .collect(),
        ),
        other => other,
    }
}

/// Parses split content and checks that it is in the canonical stored form.
fn parse_stored(owner: &ObjectId, content: &[u8]) -> Result<Json, Error> {
    let parsed = json::parse(content)
        .map_err(|e| Error::corrupt(owner, format!("split JSON content does not parse: {e}")))?;
    if parsed.to_jcs() != content {
        return Err(Error::corrupt(
            owner,
            "split JSON content is not in JCS form",
        ));
    }
    // The writer moves every long string out; one left inline is another spelling of
    // the same content under a different id.
    if has_long_string(&parsed) {
        return Err(Error::corrupt(
            owner,
            "split JSON content has a long string left inline",
        ));
    }
    Ok(parsed)
}

/// Reads a `{"$jref": ..., "$len": ...}` object. `None` if `entries` is not a reference.
fn as_reference(
    owner: &ObjectId,
    entries: &[(String, Json)],
) -> Result<Option<(ContentRef, u64)>, Error> {
    if !entries.iter().any(|(k, _)| k == JREF_KEY) {
        return Ok(None);
    }
    let bad = || Error::corrupt(owner, "malformed $jref reference in split JSON content");
    let [(k0, Json::String(hex)), (k1, Json::Number(len))] = entries else {
        return Err(bad());
    };
    if k0 != JREF_KEY || k1 != JLEN_KEY {
        return Err(bad());
    }
    let id = ObjectId::from_hex(hex).ok_or_else(bad)?;
    // Byte lengths are integers; anything a double holds exactly is far above real sizes.
    if len.fract() != 0.0 || *len <= SPLIT_THRESHOLD as f64 || *len > 9_007_199_254_740_992.0 {
        return Err(bad());
    }
    let len = *len as u64;
    Ok(Some((
        ContentRef {
            tag: ContentTag::for_len(len),
            id,
        },
        len,
    )))
}

/// What split JSON content refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRefs {
    /// The referenced content, without duplicates, in order of first use.
    pub refs: Vec<ContentRef>,
    /// Total bytes of all referenced strings, counting every use. A document can use
    /// the same long string many times, so this can be far larger than what is stored:
    /// check it against a budget before calling [`restore_json`].
    pub restored_string_bytes: u64,
}

/// Lists the content referenced from split JSON content, and how many string bytes
/// restoring it will bring back.
pub fn json_refs(owner: &ObjectId, content: &[u8]) -> Result<JsonRefs, Error> {
    fn walk(
        owner: &ObjectId,
        value: &Json,
        refs: &mut RefList,
        total: &mut u64,
    ) -> Result<(), Error> {
        match value {
            Json::Array(items) => items.iter().try_for_each(|v| walk(owner, v, refs, total)),
            Json::Object(entries) => match as_reference(owner, entries)? {
                Some((r, len)) => {
                    refs.push(r);
                    *total = total.saturating_add(len);
                    Ok(())
                }
                None => entries
                    .iter()
                    .try_for_each(|(_, v)| walk(owner, v, refs, total)),
            },
            _ => Ok(()),
        }
    }
    let parsed = parse_stored(owner, content)?;
    let mut refs = RefList::default();
    let mut total = 0;
    walk(owner, &parsed, &mut refs, &mut total)?;
    Ok(JsonRefs {
        refs: refs.list,
        restored_string_bytes: total,
    })
}

/// Restores split JSON content: every reference is replaced by its string, and the
/// result is returned in JCS form. `owner` is the id reported if the content is
/// malformed; `fetch` returns the raw bytes of an object, as in
/// [`read_content`].
pub fn restore_json<F>(owner: &ObjectId, content: &[u8], fetch: &mut F) -> Result<Vec<u8>, Error>
where
    F: FnMut(ObjectType, &ObjectId) -> Result<Vec<u8>, Error>,
{
    fn walk<F>(
        owner: &ObjectId,
        value: Json,
        fetch: &mut F,
        cache: &mut HashMap<ContentRef, String>,
    ) -> Result<Json, Error>
    where
        F: FnMut(ObjectType, &ObjectId) -> Result<Vec<u8>, Error>,
    {
        Ok(match value {
            Json::Array(items) => Json::Array(
                items
                    .into_iter()
                    .map(|v| walk(owner, v, fetch, cache))
                    .collect::<Result<_, _>>()?,
            ),
            Json::Object(entries) => match as_reference(owner, &entries)? {
                Some((r, len)) => {
                    // Each distinct string is fetched and verified once, however often
                    // the document uses it.
                    let s = match cache.entry(r) {
                        Entry::Occupied(found) => found.into_mut(),
                        Entry::Vacant(slot) => {
                            let bytes = read_content(&r, fetch)?;
                            let s = String::from_utf8(bytes).map_err(|_| {
                                Error::corrupt(&r.id, "referenced string is not UTF-8")
                            })?;
                            slot.insert(s)
                        }
                    };
                    if s.len() as u64 != len {
                        return Err(Error::corrupt(&r.id, "length does not match $len"));
                    }
                    Json::String(s.clone())
                }
                None => Json::Object(
                    entries
                        .into_iter()
                        .map(|(k, v)| Ok((k, walk(owner, v, fetch, cache)?)))
                        .collect::<Result<_, Error>>()?,
                ),
            },
            other => other,
        })
    }
    let parsed = parse_stored(owner, content)?;
    Ok(walk(owner, parsed, fetch, &mut HashMap::new())?.to_jcs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::id::object_id;

    fn owner() -> ObjectId {
        ObjectId::from_bytes([9; 32])
    }

    fn fetcher(
        objects: &ObjectSet,
    ) -> impl FnMut(ObjectType, &ObjectId) -> Result<Vec<u8>, Error> + use<> {
        let map: HashMap<ObjectId, Vec<u8>> = objects
            .as_slice()
            .iter()
            .map(|o| (o.id, o.body.clone()))
            .collect();
        move |_, id| {
            map.get(id)
                .cloned()
                .ok_or_else(|| Error::corrupt(id, "missing"))
        }
    }

    fn text(bytes: &[u8]) -> &str {
        std::str::from_utf8(bytes).unwrap()
    }

    #[test]
    fn threshold_is_exclusive_at_1024_bytes() {
        let at = "a".repeat(1024);
        let over = "b".repeat(1025);
        let raw = format!(r#"{{"at":"{at}","over":"{over}"}}"#);
        let mut objects = ObjectSet::new();
        let split = split_json(raw.as_bytes(), &mut objects).unwrap();
        let id = object_id(ObjectType::Chunk, over.as_bytes());
        assert_eq!(
            text(&split.content),
            format!(r#"{{"at":"{at}","over":{{"$jref":"{id}","$len":1025}}}}"#)
        );
        assert_eq!(
            split.refs,
            vec![ContentRef {
                tag: ContentTag::Chunk,
                id
            }]
        );
        assert_eq!(objects.len(), 1);
        assert_eq!(objects.as_slice()[0].body, over.as_bytes());
        let restored = restore_json(&owner(), &split.content, &mut fetcher(&objects)).unwrap();
        assert_eq!(text(&restored), raw);
    }

    #[test]
    fn length_is_measured_in_utf8_bytes() {
        // 342 CJK characters are 1026 bytes; 341 are 1023 bytes.
        let long = "证".repeat(342);
        let short = "证".repeat(341);
        let raw = format!(r#"["{long}","{short}"]"#);
        let mut objects = ObjectSet::new();
        let split = split_json(raw.as_bytes(), &mut objects).unwrap();
        assert_eq!(split.refs.len(), 1);
        assert!(text(&split.content).contains(r#""$len":1026"#));
        assert!(text(&split.content).contains(&short));
    }

    #[test]
    fn keys_are_never_moved_out() {
        let key = "k".repeat(2000);
        let raw = format!(r#"{{"{key}":1}}"#);
        let mut objects = ObjectSet::new();
        let split = split_json(raw.as_bytes(), &mut objects).unwrap();
        assert!(split.refs.is_empty());
        assert!(objects.is_empty());
        assert_eq!(text(&split.content), raw);
    }

    #[test]
    fn qualifying_json_is_canonicalized_even_without_long_strings() {
        let mut objects = ObjectSet::new();
        let a = split_json(b"{ \"b\": 1.0, \"a\": [true, null] }", &mut objects).unwrap();
        let b = split_json(b"{\"a\":[true,null],\"b\":1}", &mut objects).unwrap();
        assert_eq!(a, b);
        assert_eq!(text(&a.content), r#"{"a":[true,null],"b":1}"#);
        assert!(objects.is_empty());
    }

    #[test]
    fn identical_strings_share_one_object() {
        let s = "x".repeat(5000);
        let raw = format!(r#"{{"a":"{s}","b":["{s}",{{"c":"{s}"}}]}}"#);
        let mut objects = ObjectSet::new();
        let split = split_json(raw.as_bytes(), &mut objects).unwrap();
        assert_eq!(split.refs.len(), 1);
        assert_eq!(objects.len(), 1);
        assert_eq!(text(&split.content).matches("$jref").count(), 3);
        let restored = restore_json(&owner(), &split.content, &mut fetcher(&objects)).unwrap();
        assert_eq!(text(&restored), raw);
    }

    #[test]
    fn a_reused_string_is_fetched_once_and_its_full_cost_is_reported() {
        let s = "x".repeat(5000);
        let raw = format!(r#"["{s}","{s}","{s}","{s}"]"#);
        let mut objects = ObjectSet::new();
        let split = split_json(raw.as_bytes(), &mut objects).unwrap();
        let listed = json_refs(&owner(), &split.content).unwrap();
        assert_eq!(listed.refs.len(), 1);
        assert_eq!(
            listed.restored_string_bytes, 20_000,
            "four uses of 5000 bytes"
        );

        let mut inner = fetcher(&objects);
        let mut fetches = 0;
        let mut counting = |t: ObjectType, id: &ObjectId| {
            fetches += 1;
            inner(t, id)
        };
        let restored = restore_json(&owner(), &split.content, &mut counting).unwrap();
        assert_eq!(text(&restored), raw);
        assert_eq!(fetches, 1);
    }

    #[test]
    fn strings_over_one_chunk_are_referenced_as_blobs() {
        let s = "0123456789abcdef".repeat(8192); // 131072 bytes
        let raw = format!(r#"{{"big":"{s}"}}"#);
        let mut objects = ObjectSet::new();
        let split = split_json(raw.as_bytes(), &mut objects).unwrap();
        assert_eq!(split.refs.len(), 1);
        assert_eq!(split.refs[0].tag, ContentTag::Blob);
        let listed = json_refs(&owner(), &split.content).unwrap();
        assert_eq!(listed.refs, split.refs);
        assert_eq!(listed.restored_string_bytes, 131072);
        let restored = restore_json(&owner(), &split.content, &mut fetcher(&objects)).unwrap();
        assert_eq!(text(&restored), raw);
    }

    #[test]
    fn a_top_level_string_can_be_moved_out() {
        let s = "q".repeat(3000);
        let raw = format!("\"{s}\"");
        let mut objects = ObjectSet::new();
        let split = split_json(raw.as_bytes(), &mut objects).unwrap();
        assert!(text(&split.content).starts_with(r#"{"$jref":""#));
        let restored = restore_json(&owner(), &split.content, &mut fetcher(&objects)).unwrap();
        assert_eq!(text(&restored), raw);
    }

    #[test]
    fn a_long_string_at_the_deepest_level_is_not_split() {
        // Moving it out would nest the reference one level deeper than a document may be.
        let long = "a".repeat(1025);
        let (open, close) = ("[".repeat(json::MAX_DEPTH), "]".repeat(json::MAX_DEPTH));
        let deepest = format!("{open}\"{long}\"{close}");
        let mut objects = ObjectSet::new();
        assert_eq!(split_json(deepest.as_bytes(), &mut objects), None);
        assert!(objects.is_empty());
        let in_object = format!(
            "{}[\"{long}\"]{}",
            "{\"k\":".repeat(json::MAX_DEPTH - 1),
            "}".repeat(json::MAX_DEPTH - 1)
        );
        assert_eq!(split_json(in_object.as_bytes(), &mut objects), None);

        // One level up it is split, and what is stored reads back.
        let ok = format!("{}\"{long}\"{}", &open[1..], &close[1..]);
        let split = split_json(ok.as_bytes(), &mut objects).unwrap();
        assert_eq!(split.refs.len(), 1);
        let restored = restore_json(&owner(), &split.content, &mut fetcher(&objects)).unwrap();
        assert_eq!(text(&restored), ok);
        // A short string at the deepest level is no problem either.
        let short = format!("{open}\"x\"{close}");
        assert!(split_json(short.as_bytes(), &mut objects).is_some());
    }

    #[test]
    fn stored_content_with_an_inline_long_string_is_rejected() {
        let content = format!(r#"{{"s":"{}"}}"#, "y".repeat(5000));
        let mut none = |_: ObjectType, i: &ObjectId| Err(Error::corrupt(i, "missing"));
        let e = restore_json(&owner(), content.as_bytes(), &mut none).unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptObject);
        let e = json_refs(&owner(), content.as_bytes()).unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptObject);
    }

    // ---- the three cases that must not be split (SPEC 4.4 rule 4) --------------------

    #[test]
    fn not_split_when_parsing_fails() {
        let long = "a".repeat(2000);
        let mut objects = ObjectSet::new();
        for raw in [
            format!(r#"{{"a":"{long}""#),         // truncated
            format!(r#"{{"a":"{long}",}}"#),      // trailing comma
            format!(r#"{{"a":"{long}","a":1}}"#), // duplicate key
            format!("{{'a':'{long}'}}"),          // not JSON
        ] {
            assert_eq!(
                split_json(raw.as_bytes(), &mut objects),
                None,
                "{}",
                &raw[..12]
            );
        }
        assert_eq!(split_json(b"\xff\xfe", &mut objects), None);
        assert!(objects.is_empty());
    }

    #[test]
    fn not_split_when_an_object_has_a_jref_key() {
        let long = "a".repeat(2000);
        let mut objects = ObjectSet::new();
        for raw in [
            format!(r#"{{"$jref":"x","s":"{long}"}}"#),
            format!(r#"{{"s":"{long}","deep":[{{"k":{{"$jref":1}}}}]}}"#),
        ] {
            assert_eq!(split_json(raw.as_bytes(), &mut objects), None);
        }
        assert!(objects.is_empty());
        // "$jref" as a string value, or "$len" as a key, is harmless.
        assert!(split_json(br#"{"a":"$jref","$len":5}"#, &mut objects).is_some());
    }

    #[test]
    fn not_split_when_a_number_would_lose_precision() {
        let long = "a".repeat(2000);
        let mut objects = ObjectSet::new();
        for number in [
            "12345678901234567890",
            "0.1000000000000000055",
            "1e400",
            "9007199254740993",
        ] {
            let raw = format!(r#"{{"n":{number},"s":"{long}"}}"#);
            assert_eq!(split_json(raw.as_bytes(), &mut objects), None, "{number}");
        }
        assert!(objects.is_empty());
        // Ordinary decimals are fine.
        let raw = format!(r#"{{"n":0.7,"s":"{long}"}}"#);
        assert!(split_json(raw.as_bytes(), &mut objects).is_some());
    }

    // ---- reading is strict -----------------------------------------------------------

    #[test]
    fn restore_rejects_malformed_content() {
        let id = "ab".repeat(32);
        let mut none = |_: ObjectType, i: &ObjectId| Err(Error::corrupt(i, "missing"));
        let cases = [
            "{\"a\": 1}".to_owned(),        // not JCS
            "{\"b\":1,\"a\":2}".to_owned(), // not JCS
            "not json".to_owned(),
            format!(r#"{{"$jref":"{id}"}}"#), // no $len
            format!(r#"{{"$jref":"{id}","$len":2000,"x":1}}"#), // extra key
            format!(r#"{{"$jref":"{}","$len":2000}}"#, id.to_uppercase()), // uppercase id
            format!(r#"{{"$jref":"{}","$len":2000}}"#, &id[..62]), // short id
            format!(r#"{{"$jref":"{id}","$len":"2000"}}"#), // $len not a number
            format!(r#"{{"$jref":"{id}","$len":1024}}"#), // below threshold
            format!(r#"{{"$jref":"{id}","$len":2000.5}}"#), // fractional
            r#"{"$jref":17,"$len":2000}"#.to_owned(), // id not a string
        ];
        for content in cases {
            let e = restore_json(&owner(), content.as_bytes(), &mut none).unwrap_err();
            assert_eq!(e.code, ErrorCode::CorruptObject, "{content}");
            assert!(e.hint.contains(&owner().to_hex()), "{content}");
            assert_eq!(
                json_refs(&owner(), content.as_bytes()).unwrap_err().code,
                ErrorCode::CorruptObject
            );
        }
    }

    #[test]
    fn restore_checks_length_and_utf8() {
        let s = "z".repeat(2000);
        let raw = format!(r#"{{"s":"{s}"}}"#);
        let mut objects = ObjectSet::new();
        let split = split_json(raw.as_bytes(), &mut objects).unwrap();

        // Claim a different length than the stored string has.
        let lying = text(&split.content).replace("\"$len\":2000", "\"$len\":2001");
        let e = restore_json(&owner(), lying.as_bytes(), &mut fetcher(&objects)).unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptObject);

        // Point at bytes that are not UTF-8.
        let bad = vec![0xffu8; 2000];
        let mut objects = ObjectSet::new();
        let r = store_content(&bad, &mut objects);
        let content = format!(r#"{{"s":{{"$jref":"{}","$len":2000}}}}"#, r.id);
        let e = restore_json(&owner(), content.as_bytes(), &mut fetcher(&objects)).unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptObject);
    }
}
