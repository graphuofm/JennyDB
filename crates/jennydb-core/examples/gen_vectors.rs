//! Writes the format test vectors to `testdata/vectors/` (SPEC 4.8).
//!
//!     cargo run -p jennydb-core --example gen_vectors
//!
//! The vectors are produced by this implementation and are frozen after human review.
//! Do not re-run this to "fix" a failing vector test: a vector that changes means the
//! format changed.

#[path = "../tests/support/vectors.rs"]
mod support;

use std::fs;
use std::path::PathBuf;

use jennydb_core::{Commit, FORMAT_VERSION};
use serde_json::{Value, json};

const SEED: &str = "jennydb-vector-1";

fn fixed_id(byte: &str) -> String {
    byte.repeat(32)
}

/// JSON with every non-ASCII character written as `\uXXXX`, so the files survive
/// editors and tools that re-normalize Unicode.
fn to_ascii_json(value: &Value) -> String {
    let pretty = serde_json::to_string_pretty(value).expect("serialize");
    let mut out = String::with_capacity(pretty.len());
    for c in pretty.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0u16; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out.push('\n');
    out
}

fn cases() -> Vec<(&'static str, &'static str, &'static str, Value)> {
    let root = Commit::root().id().expect("root id").to_hex();
    let (a, b, c, d) = (
        fixed_id("aa"),
        fixed_id("bb"),
        fixed_id("cc"),
        fixed_id("dd"),
    );
    let (n1, n2, n3) = (fixed_id("11"), fixed_id("22"), fixed_id("33"));

    vec![
        // ---- chunks and content ----------------------------------------------------
        (
            "chunk_empty",
            "chunk",
            "The empty Chunk.",
            json!({ "data": { "hex": "" } }),
        ),
        (
            "chunk_hello",
            "chunk",
            "The Chunk holding the five bytes 'hello'.",
            json!({ "data": { "utf8": "hello" } }),
        ),
        (
            "content_65536",
            "content",
            "Exactly 65536 bytes: the largest content stored as a single Chunk.",
            json!({ "data": { "xof_seed": SEED, "len": 65536 } }),
        ),
        (
            "content_65537",
            "content",
            "65537 bytes: the smallest content that is cut with FastCDC and described by a Blob.",
            json!({ "data": { "xof_seed": SEED, "len": 65537 } }),
        ),
        (
            "blob_1mib",
            "content",
            "1 MiB of BLAKE3 XOF output: FastCDC chunk boundaries and the Blob body.",
            json!({ "data": { "xof_seed": SEED, "len": 1048576 } }),
        ),
        // ---- nodes -----------------------------------------------------------------
        (
            "node_minimal",
            "node",
            "A Node with only the required field.",
            json!({ "kind": "note" }),
        ),
        (
            "node_full",
            "node",
            "A Node with every field present. The attrs are given with spaces and unsorted keys, derived_from unsorted with a duplicate; the JSON content is small, so it is canonicalized (payload_encoding 1) but nothing is moved out.",
            json!({
                "kind": "lemma",
                "content": { "utf8": "{ \"statement\": \"a + b = b + a\",\n  \"proof\": \"by induction on a\" }" },
                "content_type": "application/json",
                "attrs": "{ \"verified\": true, \"statement\": \"add_comm\", \"steps\": 3, \"score\": 0.7 }",
                "derived_from": [b, a, b],
                "canonical_key": c,
            }),
        ),
        (
            "node_plain_content",
            "node",
            "Plain text content. An explicit application/octet-stream is the default and is left out of the body.",
            json!({
                "kind": "note",
                "content": { "utf8": "plain bytes" },
                "content_type": "application/octet-stream",
            }),
        ),
        (
            "node_json_split",
            "node",
            "JSON content with a 1025-byte string (moved out to its own Chunk) and a 1024-byte string (kept inline). Keys are unsorted and numbers are written as 1.50, 1e2 and 0.7.",
            json!({
                "kind": "tool_call",
                "content": { "concat": [
                    { "utf8": "{ \"tool\": \"search\", \"numbers\": [1.50, 1e2, 0.7],\n  \"output\": \"" },
                    { "repeat": { "utf8": "0123456789abcdef" }, "times": 64 },
                    { "utf8": "X\", \"kept\": \"" },
                    { "repeat": { "utf8": "0123456789abcdef" }, "times": 64 },
                    { "utf8": "\" }" },
                ] },
                "content_type": "application/json",
            }),
        ),
        (
            "node_json_split_blob",
            "node",
            "JSON content with a 131072-byte string: the string is larger than one Chunk, so $jref holds a Blob id.",
            json!({
                "kind": "tool_call",
                "content": { "concat": [
                    { "utf8": "{\"big\":\"" },
                    { "repeat": { "utf8": "0123456789abcdef" }, "times": 8192 },
                    { "utf8": "\"}" },
                ] },
                "content_type": "application/json",
            }),
        ),
        (
            "node_json_content_type_parameters",
            "node",
            "A content type with parameters and mixed case still counts as application/json: the content is canonicalized (payload_encoding 1). The content type itself is stored as written.",
            json!({
                "kind": "tool_call",
                "content": { "utf8": "{ \"b\": 2.0, \"a\": [true, null] }" },
                "content_type": "Application/JSON; charset=utf-8",
            }),
        ),
        (
            "node_json_not_split",
            "node",
            "JSON content that must be stored as raw bytes: the integer 12345678901234567890 cannot survive JCS, so nothing is canonicalized or moved out even though a string is long.",
            json!({
                "kind": "tool_call",
                "content": { "concat": [
                    { "utf8": "{ \"n\": 12345678901234567890, \"s\": \"" },
                    { "repeat": { "utf8": "0123456789abcdef" }, "times": 80 },
                    { "utf8": "\" }" },
                ] },
                "content_type": "application/json",
            }),
        ),
        (
            "node_nfc",
            "node",
            "Chinese text and combining characters. The attrs input is decomposed (e + U+0301, Hangul jamo, c + U+0327) and is stored in NFC; the content is bytes and is not normalized.",
            json!({
                "kind": "note",
                "content": { "utf8": "引理：cafe\u{301} 的证明" },
                "content_type": "text/plain",
                "attrs": "{\"标题\": \"引理 e\u{301} \u{1112}\u{1161}\u{11ab}\", \"fac\u{327}ade\": \"cafe\u{301}\", \"作者\": \"丁\"}",
            }),
        ),
        (
            "node_ordered",
            "node",
            "derived_from with ordered = true: the order is kept as given, duplicates included.",
            json!({ "kind": "proof_step", "derived_from": [b, a, b], "ordered": true }),
        ),
        // ---- commits ---------------------------------------------------------------
        (
            "commit_root",
            "commit",
            "The root commit. Its id is the same in every JennyDB instance.",
            json!({ "parents": [], "author": "jennydb", "created_at": 0, "generation": 0 }),
        ),
        (
            "commit_normal",
            "commit",
            "An ordinary commit on top of the root commit. adds are given unsorted with a duplicate, paths unsorted.",
            json!({
                "parents": [root],
                "adds": [n2, n1, n2],
                "retracts": [n3],
                "paths": [["plan/current", n1], ["notes/summary", n2]],
                "author": "agent-a17",
                "message": "prove lemma-42 by induction",
                "created_at": 1765152000000u64,
                "generation": 1,
                "idempotency_key": "lemma-42-attempt-1",
            }),
        ),
        (
            "commit_merge",
            "commit",
            "A merge commit with two parents. The first parent is the previous head of the target branch and stays first even though it sorts after the second.",
            json!({
                "parents": [d, a],
                "author": "merge-worker",
                "message": "merge agents/a17/lemma-42 into main",
                "created_at": 1765152060000u64,
                "generation": 7,
            }),
        ),
        (
            "commit_octopus",
            "commit",
            "Three parents given as [first, larger, smaller]: the parents after the first are sorted ascending.",
            json!({
                "parents": [c, d, a],
                "author": "merge-worker",
                "created_at": 1765152060000u64,
                "generation": 8,
            }),
        ),
        (
            "commit_path_delete",
            "commit",
            "Named-entry changes including a deletion (null) and a path with Chinese and a decomposed character, which is stored in NFC. Paths sort by their UTF-8 bytes.",
            json!({
                "parents": [a],
                "paths": [["计划/cafe\u{301}", null], ["plan/old", null], ["plan/current", n1]],
                "author": "agent-b3",
                "message": "drop the old plan",
                "created_at": 1765152120000u64,
                "generation": 3,
            }),
        ),
    ]
}

fn main() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/vectors");
    fs::create_dir_all(&dir).expect("create testdata/vectors");
    for (name, kind, description, input) in cases() {
        let expected = support::compute(kind, &input).unwrap_or_else(|e| panic!("{name}: {e}"));
        let vector = json!({
            "name": name,
            "description": description,
            "format_version": FORMAT_VERSION,
            "kind": kind,
            "input": input,
            "expected": expected,
        });
        let path = dir.join(format!("{name}.json"));
        fs::write(&path, to_ascii_json(&vector)).expect("write vector");
        println!("wrote {}", path.display());
    }
}
