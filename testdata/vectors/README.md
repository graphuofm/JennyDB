# Format test vectors (SPEC.md 4.8)

One JSON file per case: the input, the encoded bytes in hex, and the object id.
Files are ASCII-only (non-ASCII text is written as `\uXXXX`) so that editors and
git cannot silently re-normalize the Unicode inputs.

- Check:      `cargo test -p jennydb-core --test vectors`
- Regenerate: `cargo run -p jennydb-core --example gen_vectors`

Once a human has reviewed and frozen these files, any change that alters them
must bump `format_version` and ship a migration plan.

`check_independent.py` re-derives every vector with Python libraries only (no JennyDB
code), as a second opinion for the human review.

## Status: accepted, frozen at the first release

These files were produced by the first implementation. The project owner delegated the
review of the open format decisions (2026-12-08); they were re-examined and are recorded
below. The format has not been released, so nothing depends on these ids yet. From the
first tagged release on, any change that alters a vector needs a new `format_version`
and a migration plan.

## Format decisions

The spec left these points open. Each one changes bytes or ids, is marked `SPEC-GAP` in
the code, and is pinned by a vector or a test.

| # | Decision | Where | Vector |
|---|----------|-------|--------|
| 1 | "A number that a double cannot represent exactly" (4.4, 4.5) means: converting the literal to a double and printing it the JCS way changes its value. `0.7`, `1.50`, `1e2` are accepted; `12345678901234567890`, `0.1000000000000000055`, `1e400` are not. A literal reading would reject `0.7`. | `json.rs` | `node_full`, `node_json_split`, `node_json_not_split` |
| 2 | NFC (4.2 rule 4) is applied to the strings and keys inside attrs before JCS, not to the serialized attrs text. Keys that become equal after NFC are `INVALID_ATTRS`. | `node.rs` | `node_nfc` |
| 3 | An explicit `application/octet-stream` is encoded like an absent content type. | `node.rs` | `node_plain_content` |
| 4 | JSON content that qualifies is always stored in JCS form with `payload_encoding = 1`, even when no string is long enough to be moved out. | `split.rs` | `node_full` |
| 5 | `$jref` holds a Chunk id when `$len` <= 65536 and a Blob id otherwise. | `split.rs` | `node_json_split_blob` |
| 6 | "Does not parse" (4.4 rule 4) uses a strict parser: duplicate keys, unpaired surrogates, a byte order mark and nesting deeper than 128 levels all count as not parsing, so such content is stored as raw bytes. | `json.rs` | unit tests |
| 7 | Splitting applies when the content type's essence is `application/json`: parameters (`; charset=utf-8`) and ASCII case are ignored. The content type itself is stored as written. `application/ld+json`, `text/json` and others are stored as raw bytes. | `text.rs`, `prepare.rs` | `node_json_content_type_parameters` |
| 8 | Empty content is a reference to the empty Chunk; it is not the same Node as no content. A content type without content is `INVALID_ARGUMENT`. | `prepare.rs` | unit tests |
| 9 | `ordered = true` keeps `derived_from` exactly as given, duplicates included. | `prepare.rs` | `node_ordered` |
| 10 | An empty commit message is encoded like no message. An empty idempotency key is invalid. | `commit.rs` | unit tests |
| 11 | A commit must not list the same parent twice, and `generation` is 0 exactly for a commit without parents. | `commit.rs` | unit tests |
| 12 | Decoders reject unknown keys, a Blob of 65536 bytes or less, and a Blob with fewer than two chunks. | `content.rs`, `node.rs`, `commit.rs` | unit tests |
| 13 | Limits the spec does not give: `derived_from` at most 32767 entries (the `ord` column is a smallint); `content_type` at most 255 bytes, no control characters. | `node.rs`, `text.rs` | unit tests |
| 14 | The 65536- and 65537-byte vectors use the first bytes of the same BLAKE3 XOF stream as the 1 MiB vector (seed `jennydb-vector-1`). | `gen_vectors.rs` | `content_65536`, `content_65537` |
| 15 | NFC means NFC as of Unicode 18.0.0. The normalization tables are frozen by pinning the `unicode-normalization` crate; code points assigned by later Unicode versions are left as they are. Without this, a library upgrade could give the same text a different id. | `text.rs`, `Cargo.toml` | unit test |
| 16 | U+0000 is not allowed in any text field or inside attrs. Postgres `text` and `jsonb` cannot store it, so such an object could never reach the query tables. | `text.rs`, `node.rs` | unit tests |
| 17 | A JSON document whose long string sits at the deepest allowed nesting level (128) is not split: the reference object would be one level deeper than a document may be, and could never be read back. It is stored as raw bytes. | `split.rs` | unit test |
| 18 | Stored content must be in the form the writer produces: split JSON with a long string left inline is rejected, and a Blob whose chunks are smaller than the chunker's minimum (other than the last) is rejected on read. Otherwise the same content could exist under several ids. | `split.rs`, `content.rs` | unit tests |
| 19 | A Commit must fit the query tables: at most 32767 parents, `generation` below 2^63, `created_at` at most 8,640,000,000,000,000 ms. One commit changes a path at most once and does not both add and retract the same Node. | `commit.rs` | unit tests |
| 20 | `-0` and `-0.0` are accepted and read back as `0`, as JCS prescribes. The sign of zero is the one thing about a number that canonicalization drops. | `json.rs` | unit test |

Decision 15 means the NFC tables are never upgraded within `format_version` 1. A code
point that Unicode assigns after 18.0.0 is stored exactly as written.

The Rust crates that decide bytes are pinned to exact versions: `fastcdc` (cut points),
`unicode-normalization` (NFC tables) and `ryu-js` (number formatting in JCS).
