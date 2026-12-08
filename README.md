# JennyDB

Git-style versioned memory for AI agents, inside your existing Postgres.

Agents store their work as facts. Identical content is stored once, every agent works
on its own branch, finished work merges back into `main` without conflicts, and every
fact can be traced to the facts it was derived from and to the agent that produced it.

- **Postgres is the only dependency.** No extensions, no superuser, no extra services.
  Runs on managed Postgres such as Amazon RDS. Postgres 15 to 18.
- **Built for agents.** A small set of git-like verbs over MCP, structured output,
  errors that say what to do next, writes that are safe to retry.
- **Light.** One static binary (CLI and MCP server) and a Python SDK, both on a Rust core.

## Status: early development

JennyDB is being built in the open and is **not ready for use**.

| | |
|---|---|
| Object format | Implemented, **not frozen**. Ids may still change. |
| Database schema | Migrations exist, **not released**. They may still change. |
| Permissions | Hardened and attacked by independent reviewers, see [docs/security.md](docs/security.md). |
| Releases | None. Nothing is published to PyPI or crates.io. |
| License | Not chosen yet. Until a license is added, the code is here to be read. |

What exists today:

| Part | State |
|---|---|
| Object format: canonical encoding, hashing, chunking, compression, JSON splitting | done, with test vectors |
| Schema migrations, `jennydb init`, `jennydb doctor` | done |
| TLS connections (`sslmode`, `sslrootcert`) | done |
| Task leases and shared key-value store | done |
| Writes, commits, branches (deduplicated, safe under concurrency) | done |
| Queries in plain SQL: `nodes_at`, `path_at`, `diff`, `log`, `derivation`, `stats` | done |
| Merge: fast-forward, union of nodes, path policies, conflicts, gates, verification of what is merged | done |
| Merge queue, `merge-worker`, external gate commands | done |
| Garbage collection (`jennydb gc`) | done |
| Command line: every command, `--json`, exit codes, `jennydb.toml` | done |
| Python SDK, MCP server | not started |

## Try what is there

You need Rust 1.88 or newer and a Postgres 15+ database.

```sh
cargo build --release -p jennydb-cli        # builds target/release/jennydb

export JENNYDB_URL='postgresql://user:password@host:5432/dbname?sslmode=verify-full'
./target/release/jennydb init               # creates the jennydb schema and the branch main
./target/release/jennydb doctor             # checks the installation, says how to fix problems
```

Then, as an agent or by hand:

```sh
jennydb branch create agents/me/lemma-42                # your own branch, from main
jennydb put agents/me/lemma-42 --kind lemma --text 'n + 0 = n' --attr verified=true
jennydb nodes agents/me/lemma-42 --where '{"verified": true}'
jennydb merge request agents/me/lemma-42                # ask for it to be merged into main
jennydb merge-worker --once                             # (as the merger role) process the queue
jennydb log main
jennydb schema                                          # tables and SQL functions, for writing queries
```

`jennydb --help` lists every command.

`init` needs a user that may create roles. Without one, `jennydb init --no-roles` works
but leaves row-level security off; `doctor` will warn about it.

Every command takes `--json` and then prints one envelope, the same shape the MCP
server will use:

```json
{"ok": false, "error": {"code": "NOT_INITIALIZED", "message": "This database has no jennydb schema.", "hint": "Ask an admin to run `jennydb init`."}}
```

### Connecting

`JENNYDB_URL` is a normal Postgres connection string, with the usual `sslmode` values:

| sslmode | Encrypted | Certificate checked | Host name checked |
|---|---|---|---|
| `disable` | no | – | – |
| `prefer` (default) | if the server offers it | no | no |
| `require` | yes | no | no |
| `verify-ca` | yes | yes | no |
| `verify-full` | yes | yes | yes |

Use `verify-full` for anything that is not on your own machine. For a server with a
private certificate authority, add `sslrootcert=/path/to/ca.pem` (for Amazon RDS, the
RDS certificate bundle). Prefer the environment variable over `--url`: command-line
arguments are visible to other users of the machine.

## Development

```sh
docker compose up -d          # Postgres 17 on localhost:5432, used by the tests
cargo test --workspace
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings
```

Tests run against a real Postgres and fail if it is not reachable. Set
`JENNYDB_TEST_URL` to use another server; set `JENNYDB_SKIP_PG=1` to skip them.

Security model and deployment checklist: [docs/security.md](docs/security.md).

The byte format is a hard contract once released: the vectors in
[testdata/vectors](testdata/vectors) pin it, and its fine print is listed in
[testdata/vectors/README.md](testdata/vectors/README.md). Comments in the code cite
sections of the design specification ("SPEC 4.3"); the specification will be published
with the first release.

## Authors

JennyDB is developed jointly by Jiacheng Ding and Prof. Xiaofei Zhang.
