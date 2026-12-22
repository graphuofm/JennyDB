# Changelog

Every release of JennyDB, newest first. Three version numbers are kept apart: the
software version (below), the object `format_version`, and the schema migrations.
`jennydb version` prints all three.

## 0.1.4 (2026-12-22)

**Upgrading from 0.1.2:** upgrade every client first, then run `jennydb init` once as the
owner of the schema. It adds schema migrations 4 to 6, which older clients refuse.
Version 0.1.3 was never published, so this release also brings what is listed under it in
the changelog: links between facts and `jennydb_impact`, access rules, who each database
role is, and sign-in with short-lived company tokens (`JENNYDB_PASSWORD_COMMAND`).

- **An empty answer says why.** When the filters of `jennydb_query` match nothing, the
  result says how many facts there are without them, and lists the kinds and attribute
  keys in use. The description of `where` no longer shows an example key: models copied
  it, got an empty list, and took it to mean that nothing was known.
- **Listings stay fast as history grows.** `jennydb_query` took up to a second or more on
  a line of 1000 to 2700 commits, because Postgres picked a bad plan; it now takes about
  10 ms there. Merges on such histories are faster too, once **schema migration 6** is
  applied.
- **Correcting a wrong fact.** The instructions of the MCP server now give all the
  steps, including `jennydb_retract`: a `supersedes` link alone leaves the wrong fact in
  every listing. `jennydb_read` says when a fact has been withdrawn or replaced, and
  `jennydb_impact` (also `jennydb impact` and `Database.impact`) marks dependents that a
  newer version has already replaced.
- `jennydb_claim` says who holds a key when a release releases nothing.
- **Access rules from Python.** `Database.access_rules`, `grant_access`, `revoke_access`,
  `allowed`, `principals`, `set_principal` and `remove_principal` do what
  `jennydb access` does.
- Input mistakes in access rules, such as a note that is too long or a role that does
  not exist, are named instead of reported as `INTERNAL`.
- **Postgres 19** is tested in CI like 15 to 18, and `jennydb doctor` no longer warns
  about it.
- **PgBouncer in transaction mode** is tested in CI. It needs PgBouncer 1.21 or newer
  with `max_prepared_statements` above 0; without that, the error now says what to
  change instead of `INTERNAL`. Use 1.26.2 or newer, which fixes security holes in
  transaction mode. See "Behind PgBouncer" in the README.

## 0.1.3 (not published; part of 0.1.4)

- **Links between facts, and what a wrong fact affects.** `jennydb_link` (and
  `jennydb link`, `Branch.link`) records how one fact relates to another, like a
  counterexample that `contradicts` a lemma, or a new result that `supersedes` an old
  one. `jennydb_impact` (and `jennydb impact`, `Database.impact`) lists everything
  derived from a fact, directly or not, and the links to it, on every branch, with who
  wrote each and whether a given branch still shows it. A link is an ordinary fact of
  kind `link`: it is merged, retracted and attributed like any other.
- **Who may do what.** `jennydb access grant ROLE branch|merge PATTERN` limits which
  branches the members of a role may create (`teams/a/*`) and which targets they may
  ask to merge into (`teams/a/main`). The database enforces the rules for every client;
  revoked rules are kept. `jennydb_status` and `jennydb status` show an agent its own
  rules, and a refusal names what is allowed.
- **Who is who.** `jennydb access describe ROLE --name ... --kind person|agent|service
  --responsible ROLE` records who a database login is and who answers for it; every
  attestation then shows it (`db_user_is`), in `why`, `impact` and the SDK.
- **Company sign-in.** `JENNYDB_PASSWORD_COMMAND` names a command that prints the
  password, run for new connections: the short-lived tokens of Amazon RDS IAM,
  Microsoft Entra ID or Google Cloud SQL IAM work without storing a password. What it
  prints is never shown; when it fails, its error output is.
- **Schema migrations 4 and 5** add query functions, access rules and principals. Run
  `jennydb init` once as the owner of the schema; until then everything else keeps
  working, and `jennydb doctor` says what is pending.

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
