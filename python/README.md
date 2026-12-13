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

Postgres 15 to 18 is the only dependency: no extensions, no superuser, no extra
services. The database is set up once with the `jennydb` command line (`jennydb init`),
which is also an MCP server for agents.

Installation of the command line, the full documentation and the source are at
<https://github.com/graphuofm/JennyDB>.

JennyDB is source-available under the Functional Source License 1.1 (FSL-1.1-ALv2):
free to use, modify and run inside your company, not to be resold as a competing
product. Each release becomes Apache-2.0 after two years.
