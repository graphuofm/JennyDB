# Changelog

Every release of JennyDB, newest first. Three version numbers are kept apart: the
software version (below), the object `format_version`, and the schema migrations.
`jennydb version` prints all three.

## Unreleased

- Dependencies: `serde` 1.0.230, because 1.0.229 was withdrawn by its authors.
- The Python package has a project page on PyPI.
- `jennydb-core` 0.1.0 is on crates.io.

## 0.1.0 (2026-12-12)

The first release.

- **Object format 1**: canonical encoding, BLAKE3 ids, content-defined chunking,
  compression and JSON splitting, pinned by the test vectors in `testdata/vectors/`.
- **Schema migrations 0001 to 0003**: tables, roles with row-level security, and the
  query functions `nodes_at`, `path_at`, `diff`, `log`, `derivation` and `stats`.
  No extensions and no superuser; Postgres 15 to 18.
- **Writes, commits and branches**: deduplicated, idempotent and safe under
  concurrency.
- **Merge**: fast-forward, union of nodes, path policies, conflicts, gates, a merge
  queue and `jennydb merge-worker`.
- **Task leases, a shared key-value store, and garbage collection.**
- **Command line** `jennydb`: every operation, `--json` output, stable exit codes,
  `jennydb.toml`.
- **MCP server** `jennydb mcp`: twelve tools over standard input and output.
- **Python SDK** `import jennydb`: typed, one abi3 wheel for Python 3.9 and newer.
- **TLS** with the usual `sslmode` values and `sslrootcert`.
- Released as a static Linux binary (x86_64, arm64), Python wheels, and best-effort
  macOS builds, under the Functional Source License 1.1 (Apache-2.0 after two years).

Not yet tested on Amazon RDS or behind a connection pooler.
