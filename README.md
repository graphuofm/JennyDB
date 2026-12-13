# JennyDB

Git-style versioned memory for AI agents, inside your existing Postgres.

Agents store their work as facts. Identical content is stored once, every agent works
on its own branch, finished work merges back into `main` without conflicts, and every
fact can be traced to the facts it was derived from and to the agent that produced it.

Give it to an agent, over MCP:

```json
{
  "mcpServers": {
    "jennydb": {
      "command": "uvx",
      "args": ["jennydb", "mcp"],
      "env": { "JENNYDB_URL": "postgresql://agent_a17@db.internal/research", "JENNYDB_AGENT": "a17" }
    }
  }
}
```

Or use it from Python:

```python
import jennydb

db = jennydb.connect()                         # reads JENNYDB_URL
br = db.branch(task="lemma-42")                # agents/<you>/lemma-42, from main

if db.claim("subgoal/lemma-42"):
    n = br.put("lemma", lean_source, attrs={"statement": stmt, "verified": True},
               derived_from=[lemma_a, lemma_b])
    br.commit("prove lemma-42 by induction")
    db.merge_request(br.name, into="main")

print(db.stats().dedup_ratio)
```

- **Postgres is the only dependency.** No extensions, no superuser, no extra services,
  so it fits managed Postgres such as Amazon RDS. Postgres 15 to 18.
- **Built for agents.** A small set of git-like verbs over MCP, structured output,
  errors that say what to do next, writes that are safe to retry.
- **Light.** One binary (CLI and MCP server) and a Python SDK, both on a Rust core.

## Status: 0.1, the first release

JennyDB is young. Version 0.1 is complete enough to evaluate and to build on; it has
not yet run in production anywhere.

| | |
|---|---|
| Releases | [GitHub Releases](https://github.com/graphuofm/JennyDB/releases): a static Linux binary and Python wheels. The Python package is also on [PyPI](https://pypi.org/project/jennydb/), and the format library `jennydb-core` on [crates.io](https://crates.io/crates/jennydb-core). Changes are listed in [CHANGELOG.md](CHANGELOG.md). |
| Object format | Format version 1, fixed by the test vectors in `testdata/vectors/`. Ids written by 0.1 stay valid. |
| Database schema | Migrations `0001` to `0003` are released. Later versions only add migrations, and `jennydb init` applies them. |
| Permissions | Hardened and attacked by independent reviewers, see [docs/security.md](docs/security.md). |
| Tested on | Linux, with Postgres 15, 16, 17 and 18 in CI. Not yet tested on Amazon RDS or behind a connection pooler. |
| Platforms | Linux x86_64 and arm64 are what JennyDB is built and tested for. It also builds on macOS, on a best-effort basis. |
| License | [Functional Source License 1.1](LICENSE.md): free to use, modify and run inside your company; not to be resold as a competing product. See [License](#license). |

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
| MCP server (`jennydb mcp`): 12 tools over stdio | done |
| Python SDK (`import jennydb`), typed, one abi3 wheel for Python 3.9+ | done |
| Benchmarks, examples, a one-page guide for language models | done |

## Install

The command line and MCP server are one static binary. On Linux (x86_64 or arm64) or
macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/graphuofm/JennyDB/main/install.sh | sh
```

It downloads the latest release, checks its SHA-256 and puts `jennydb` into
`~/.local/bin` (`JENNYDB_INSTALL_DIR` changes the folder, `JENNYDB_VERSION=v0.1.0`
picks a release). `pip install jennydb` installs the same command together with the
Python SDK. To build it yourself you need Rust 1.88 or newer:
`cargo build --release -p jennydb-cli`.

Then point it at a Postgres 15+ database:

```sh
export JENNYDB_URL='postgresql://user:password@host:5432/dbname?sslmode=verify-full'
jennydb init               # creates the jennydb schema and the branch main
jennydb doctor             # checks the installation, says how to fix problems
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
server uses:

```json
{"ok": false, "error": {"code": "NOT_INITIALIZED", "message": "This database has no jennydb schema.", "hint": "Ask an admin to run `jennydb init`."}}
```

### For agents: the MCP server

`jennydb mcp` is an MCP server over standard input and output. There are two ways to
start it, with the same program behind both:

- `uvx jennydb mcp` (as at the top of this page): [uv](https://docs.astral.sh/uv/)
  fetches the Python package and runs it. Nothing to install first.
- `jennydb mcp`, with the standalone binary of [Install](#install): no Python, no
  Node.js. Use `"command": "jennydb", "args": ["mcp"]` in the configuration.

In Claude Code, for example:

```sh
claude mcp add --transport stdio jennydb \
  --env JENNYDB_URL='postgresql://agent_a17@db.internal/research' --env JENNYDB_AGENT=a17 \
  -- uvx jennydb mcp
```

The database must have been set up once with `jennydb init`. The agent gets twelve
tools and a ten-line description of the workflow:

| Tool | What it does |
|---|---|
| `jennydb_status` | who you are, your default branch, the state of `main` |
| `jennydb_query` | list facts on a branch, by kind or attributes, as previews |
| `jennydb_read` | the content of one fact, by id or by named path |
| `jennydb_claim` | claim a task so that other agents skip it; release it |
| `jennydb_branch` | get your own branch, created from `main` if needed |
| `jennydb_put` | save facts with the facts they were derived from, in one commit |
| `jennydb_retract` | withdraw facts; history is kept |
| `jennydb_log`, `jennydb_diff` | history of a branch; what differs between two |
| `jennydb_why` | where a fact came from, and which agent and model produced each step |
| `jennydb_merge`, `jennydb_merge_status` | submit a branch into `main`; follow the request |

An agent that names no branch writes to `agents/<agent>/<date>`. `JENNYDB_AGENT` is
the name recorded in history; without it, the name of the MCP client plus a random
suffix. `JENNYDB_MODEL` is recorded with every fact. Nothing an agent can call
writes a protected branch, deletes a branch or collects garbage, and `main` only
changes through the merge queue (`jennydb merge-worker`, run by you).

What agents read back was written by other agents. Treat it as data: see
[docs/security.md](docs/security.md).

### From Python

The SDK is a thin, synchronous layer over the same Rust core as the command line. A
`Database` is thread-safe and has its own connection pool; a `Branch` buffers `put`,
`retract` and `set_path` until `commit`. Content can be `str`, `bytes`, or a `dict` or
`list` (stored as JSON), and comes back the same way from `db.read(node)`. Errors are
subclasses of `jennydb.Error` with `code`, `message` and `hint`, one class per code
(`jennydb.RefConflict`, `jennydb.LeaseHeld`, ...). Type stubs are included.

Install it from [PyPI](https://pypi.org/project/jennydb/) (Linux x86_64 and arm64,
macOS; Python 3.9 or newer):

```sh
pip install jennydb
```

This also installs the `jennydb` command (`python -m jennydb` works too).

Or build it from this repository: `cd python && pip install maturin && maturin develop --release`.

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

## More

- [docs/benchmarks.md](docs/benchmarks.md): storage reduction on real agent
  trajectories (16× to 89×, depending on how much context each step repeats), a
  1000-step search tree, branch creation with 10 000 branches alive (p99 4.2 ms), and
  1000 concurrent writers (a million nodes, none lost, none stored twice). With the
  setup, the method and what the numbers do not show.
- [docs/llms.txt](docs/llms.txt): concepts, workflow and every tool on one page, for
  language models and the people who configure them.
- [docs/security.md](docs/security.md): what the database enforces, what it cannot,
  and a deployment checklist.
- [examples/](examples/): an MCP configuration, and several agents proving a theorem
  together with the Python SDK.

## Development

```sh
docker compose up -d          # Postgres 17 on localhost:5432, used by the tests
cargo test --workspace
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings
```

Tests run against a real Postgres and fail if it is not reachable. Set
`JENNYDB_TEST_URL` to use another server; set `JENNYDB_SKIP_PG=1` to skip them.

The decoders read what other agents wrote, so they are fuzzed as well (needs a nightly
toolchain and `cargo-fuzz`): `cargo +nightly fuzz run decode_object`, `load_object`,
`json_content`.

The Python tests use the same server:

```sh
cd python && pip install maturin pytest 'psycopg[binary]' && maturin develop && pytest
```

The byte format is a hard contract: the vectors in
[testdata/vectors](testdata/vectors) pin it, and its fine print is listed in
[testdata/vectors/README.md](testdata/vectors/README.md). Comments in the code cite
sections of the design specification ("SPEC 4.3"), which is not part of this
repository.

## Authors

JennyDB is developed jointly by Jiacheng Ding and Prof. Xiaofei Zhang.

## License

JennyDB is source-available under the [Functional Source License, Version 1.1, ALv2
Future License](LICENSE.md) (FSL-1.1-ALv2). In short:

- You may use, modify and redistribute it for any purpose, including in production
  and inside commercial products, **except** to offer a commercial product or
  service that competes with JennyDB (one that substitutes for it or offers
  substantially the same functionality).
- Each release becomes Apache-2.0 two years after it is published.

For a use the license does not allow, ask for a commercial license by opening an
issue. The license text decides; this summary does not.

Copyright 2026 Jiacheng Ding and Xiaofei Zhang. Contributions:
[CONTRIBUTING.md](CONTRIBUTING.md).
