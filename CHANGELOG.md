# Changelog

Every release of JennyDB, newest first. Three version numbers are kept apart: the
software version (below), the object `format_version`, and the schema migrations.
`jennydb version` prints all three.

## 0.1.2 (2026-12-20)

- **Who did what, recorded by Claude Code hooks.** `jennydb hook settings` prints
  hooks for `.claude/settings.json` (locally or `--ssh` to the database's server).
  With them, every JennyDB call carries Claude Code's own id of the calling subagent
  or session, so each subagent has its own name, branches and claims; every tool call
  and final report is kept on that agent's `runs/` branch; and `jennydb why` leads
  from a fact to its author and what the author did. The agents need not do anything.
- **Several agents on one MCP server**, such as the subagents of one Claude Code
  session. They share one `jennydb mcp`, and nothing in their calls tells them apart,
  so until now their claims did not keep them apart and a tool called without a
  branch could write to, or submit, another agent's branch. Now, with nothing asked
  of the agents:
  - once more than one branch has been made through a server, `jennydb_put`,
    `jennydb_retract` and `jennydb_merge` need the branch named instead of guessing;
    `jennydb_branch` and `jennydb_status` say so;
  - every `jennydb_claim` gets its own `claim_id` (the holder is `<agent>#<id>`), so a
    claim holds against other calls under the same name. Pass the `claim_id` to
    extend or release it.
- **Merges say whether your work got in.** A done merge request now reports its
  `outcome` (`fast_forward`, `merged`, `already_merged`) and the `conflicts` it
  recorded: paths where the target kept its own value. Before, a request whose
  changes were stopped by a conflict looked like a plain success. `jennydb_merge`
  waits for the result (`wait_seconds`, 20 by default), `jennydb_merge_status` can
  wait too, and a request still waiting says how many are ahead of it and what to
  call next. `jennydb merge status` shows the same.
- **Listings at real scale.** `jennydb_query` lists only the current version of a
  path that was written again (`include_replaced` for all of them), gives each fact
  its `paths`, filters by `path_prefix`, returns a `total`, and can return only some
  `fields` with shorter previews (`preview_chars`). `jennydb nodes` has
  `--path-prefix`, `--current` and the total. `jennydb_read` names the closest
  existing paths when a path is not found.
- **Reading and writing.** `jennydb_read` returns JSON content as JSON, says so when
  JSON is cut short (`truncated`, with a note to read it in full), and reads up to 50
  `paths` in one call. In `jennydb_put`, `derived_from` can name an earlier fact of
  the same call as `"$0"`, `"$1"`, ... Text is sent as UTF-8, not `\u` escapes.
  JSON keys still come back in canonical order (object format 1).
- **Quiet connections stay open.** `jennydb mcp` pings the client every 30 seconds
  (`JENNYDB_MCP_KEEPALIVE_SECONDS`), so a connection through ssh is not dropped while
  idle and the next call does not fail with "Connection closed". The README shows how
  to run the server over ssh, which also serves Windows, and how to connect over a
  Unix socket.
- With the 2026-07-28 MCP protocol, which has no initialize, the client's name is
  read from each request.
- `jennydb_status` and `jennydb status` list the claims that are held, with their
  holders and expiry.
- Command line: `jennydb --version` and `-V`; `jennydb status`; `jennydb put --path`
  and `--derived-from`; help for every `put` argument; after the first `jennydb init`,
  the SQL to give agents and the merge worker logins of their own; `jennydb stats`
  explains its ratio.
- MCP: `ref` also accepts `branch`, and `source` accepts `branch`. Claims last an hour
  by default instead of ten minutes.
- Every MCP tool takes an optional `agent`, the caller's own short name (like
  `"A3"`): the caller then acts as `<JENNYDB_AGENT>.<name>`, with its own branches
  and default branch, and is named so in history.

## 0.1.1 (2026-12-12)

- **`uvx jennydb mcp`**: the Python package now installs the `jennydb` command, the
  same program as the standalone binary, so an MCP client can start the server with
  one line and nothing installed first. `pip install jennydb` gives the SDK and the
  command; `python -m jennydb` works too.
- JennyDB is listed in the MCP Registry as `io.github.graphuofm/jennydb`
  (`server.json`).
- The Python package has a project page on PyPI.
- `jennydb-core` is on crates.io.
- Dependencies: `serde` 1.0.230, because 1.0.229 was withdrawn by its authors.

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
