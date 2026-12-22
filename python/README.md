# JennyDB

Git-style versioned memory for AI agents, inside your existing Postgres.

Agents store their work as facts. Identical content is stored once, every agent works
on its own branch, finished work merges back into `main` without conflicts, and every
fact can be traced to the facts it was derived from and to the agent that produced it.

```sh
pip install jennydb
```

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

An admin can say from Python, as with `jennydb access`, who may create which branches
and merge into which targets, and who each database role is:

```python
db.grant_access("team_a", "branch", "teams/a/*", note="team A works here")
db.allowed("alice", "branch", "teams/a/lemma-42")
db.set_principal("lit_agent", name="Literature agent", kind="agent", responsible="alice")
```

Postgres 15 to 19 is the only dependency: no extensions, no superuser, no extra
services.

## The command line and the MCP server

The package also installs the `jennydb` command. Set a database up once:

```sh
export JENNYDB_URL='postgresql://user:password@host:5432/dbname?sslmode=verify-full'
jennydb init
jennydb doctor
```

`jennydb mcp` is an MCP server over standard input and output, with twelve tools for
agents (branch, put, query, read, claim, merge, why, ...). With
[uv](https://docs.astral.sh/uv/) nothing has to be installed first:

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

<!-- mcp-name: io.github.graphuofm/jennydb -->

Installation of the command line, the full documentation and the source are at
<https://github.com/graphuofm/JennyDB>.

JennyDB is source-available under the Functional Source License 1.1 (FSL-1.1-ALv2):
free to use, modify and run inside your company, not to be resold as a competing
product. Each release becomes Apache-2.0 after two years.
