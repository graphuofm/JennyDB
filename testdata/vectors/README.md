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

## Status: generated, NOT yet frozen

These files were produced by the first implementation and wait for human review
(SPEC 4.8, task T4). Until they are approved, nothing that depends on object ids
(T6 onwards) should be built.

## Decisions to confirm before freezing

The spec left these points open. Each one changes bytes or ids, so each was decided
provisionally, marked `SPEC-GAP` in the code, and pinned by a vector. Changing any of
them after the freeze means a new `format_version`.

| # | Decision | Where | Vector |
|---|----------|-------|--------|
| 1 | "A number that a double cannot represent exactly" (4.4, 4.5) means: converting the literal to a double and printing it the JCS way changes its value. `0.7`, `1.50`, `1e2` are accepted; `12345678901234567890`, `0.1000000000000000055`, `1e400` are not. A literal reading would reject `0.7`. | `json.rs` | `node_full`, `node_json_split`, `node_json_not_split` |
| 2 | NFC (4.2 rule 4) is applied to the strings and keys inside attrs before JCS, not to the serialized attrs text. Keys that become equal after NFC are `INVALID_ATTRS`. | `node.rs` | `node_nfc` |
| 3 | An explicit `application/octet-stream` is encoded like an absent content type. | `node.rs` | `node_plain_content` |
| 4 | JSON content that qualifies is always stored in JCS form with `payload_encoding = 1`, even when no string is long enough to be moved out. | `split.rs` | `node_full` |
| 5 | `$jref` holds a Chunk id when `$len` <= 65536 and a Blob id otherwise. | `split.rs` | `node_json_split_blob` |
| 6 | "Does not parse" (4.4 rule 4) uses a strict parser: duplicate keys, unpaired surrogates, a byte order mark and nesting deeper than 128 levels all count as not parsing, so such content is stored as raw bytes. | `json.rs` | unit tests |
| 7 | Splitting applies only when `content_type` is exactly `application/json` (no parameters). | `prepare.rs` | unit tests |
| 8 | Empty content is a reference to the empty Chunk; it is not the same Node as no content. A content type without content is `INVALID_ARGUMENT`. | `prepare.rs` | unit tests |
| 9 | `ordered = true` keeps `derived_from` exactly as given, duplicates included. | `prepare.rs` | `node_ordered` |
| 10 | An empty commit message is encoded like no message. An empty idempotency key is invalid. | `commit.rs` | unit tests |
| 11 | A commit must not list the same parent twice, and `generation` is 0 exactly for a commit without parents. | `commit.rs` | unit tests |
| 12 | Decoders reject unknown keys, a Blob of 65536 bytes or less, and a Blob with fewer than two chunks. | `content.rs`, `node.rs`, `commit.rs` | unit tests |
| 13 | Limits the spec does not give: `derived_from` at most 32767 entries (the `ord` column is a smallint); `content_type` at most 255 bytes, no control characters. | `node.rs`, `text.rs` | unit tests |
| 14 | The 65536- and 65537-byte vectors use the first bytes of the same BLAKE3 XOF stream as the 1 MiB vector (seed `jennydb-vector-1`). | `gen_vectors.rs` | `content_65536`, `content_65537` |
