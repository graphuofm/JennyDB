# Security model

JennyDB lives inside your Postgres and is used by many agents that are only partly
trusted: an agent can be wrong, and it can be manipulated by text it reads. This page
says what the database enforces, what it cannot enforce, and how to deploy accordingly.

Status: this page describes what JennyDB 0.1 enforces.

## Roles

| Role | Who | May |
|---|---|---|
| owner | whoever ran `jennydb init` | everything; row-level security does not apply to it |
| `jennydb_admin` | operators | garbage collection, protect branches, legal holds, override leases |
| `jennydb_merger` | the merge worker | move any branch, including protected ones; process the merge queue |
| `jennydb_agent` | each agent | add objects, nodes and commits; create, move and delete **its own** branches; claim leases; request merges |
| `jennydb_reader` | people, dashboards | read |

Give every agent its own login role that is a member of `jennydb_agent`, and every
team a group role that its agents and people are members of: access rules
(`jennydb access grant`) are written for group roles. Everything
below that says "its own" is decided by the database role, not by a name the agent sends.

## What the database enforces

- **`main` moves only through the merge worker.** Protected branches cannot be written,
  re-pointed, renamed or un-protected by agents (row-level security and column grants).
- **History is closed.** The parents, adds, retracts, paths and attestations of a commit,
  and the derivation sources of a node, can be written only by the transaction that
  creates that commit or node. Nobody, not even the owner by accident, can add rows to a
  commit that already exists. Agents cannot update or delete anything in the
  append-only tables.
- **Agents own their branches.** An agent cannot move or delete another agent's branch,
  cannot make its own branch protected, cannot set a legal hold, and cannot change who
  owns a branch. Tags never move.
- **Writes are attributed.** Every object, node, commit, attestation, lease, key-value
  write and merge request is stamped with the database role that wrote it (`db_user`).
  Agents cannot set or change the stamp. The names agents state about themselves
  (`author`, `agent`, `holder`, `enqueued_by`) are kept as stated, next to the stamp.
- **Leases belong to the role that took them.** Stating another agent's holder name does
  not let you extend, take or release its lease.
- **Branch changes are audited.** Every creation, move and deletion of a branch is
  recorded in a hash chain per branch that agents cannot write. `jennydb doctor`
  re-computes the chain and reports edited or removed entries.
- **Merge requests cannot be forged as finished.** Agents can enqueue a request; they
  cannot set its status or result.
- **Identity survives `SET ROLE`.** Attribution uses the role chosen with `SET ROLE`,
  unless that is one of the shared `jennydb_*` group roles, in which case it uses the
  login role. An agent cannot hide behind `SET ROLE jennydb_agent`.
- **Agents cannot lock tables.** They hold no table-level UPDATE or DELETE right, which
  is what `LOCK TABLE` in an exclusive mode needs. Branches and leases are removed
  through two narrow functions, `jennydb.delete_ref` and `jennydb.release_lease`.
- **The merge worker is limited too.** It can move any branch and record the outcome of
  merge requests. It cannot delete or re-create other roles' branches, change who owns a
  branch or whether it is protected, or rewrite who asked for a merge.
- **A branch under legal hold is frozen** for its owner, and a protected or held branch
  cannot be deleted by anyone until an admin releases it.
- **The merge worker does not take orders about protected branches.** For a protected
  target it applies its own configured policy and ignores the one sent with the request.
  For an unprotected target it merges only when the role that asked owns that branch,
  so the queue cannot be used to write into someone else's branch.
- **Access rules** (`jennydb access`, migration 5) narrow who may create branches with
  which names and ask for merges into which targets. Triggers on `jennydb.refs` and
  `jennydb.merge_queue` enforce them for every client. Rules can only be added and
  revoked by admins, revoked rules stay in the table with who revoked them, and no role
  but the owner can delete one. They never widen what the roles above allow.
- **Who a role is** (`jennydb access describe`) is set by admins only; an agent cannot
  name itself after a person.
- **Privileged functions are not reachable.** No trigger function, and no function that
  runs with the owner's rights other than the two delete helpers, can be executed by any
  role. The audit function also refuses to run for any table but `jennydb.refs`.

## What the database cannot enforce

Postgres cannot compute BLAKE3 or decode JennyDB objects without an extension, and
JennyDB does not use extensions. So:

- **Content is verified by readers, not by the database.** Every read re-hashes what it
  got and fails with `CORRUPT_OBJECT` if it does not match the id.
- **A new id can be taken first.** An agent can store garbage under an id before the
  honest writer does; the honest write is then a no-op and reads of that id fail until an
  operator removes the bad row. The same holds for the query rows of a new node or commit.
  This damages availability of that one piece of content, never the content of `main`:
  before anything is merged, every commit and node the target does not have yet is
  checked against its object (the bytes hash to the id, and the query rows say exactly
  what the object says, including that a commit's generation follows from its parents).
  Anything inconsistent stops the merge. The bad row carries the `db_user` of whoever
  wrote it, and honest writers of the same id get `CORRUPT_OBJECT` naming that role.
- **The key-value store is shared.** Any agent may write any key; the version check
  prevents lost updates, not unwanted ones.
- **An agent can make others wait, for a while.** A row an agent may write (a key of the
  shared key-value store, a lease of its own role, a branch name it has inserted in a
  transaction it keeps open) blocks other writers of that row. Nothing waits without
  end: every connection has a lock timeout of two minutes, after which the caller gets
  an error that says to retry, and an MCP tool call is limited to five minutes. Merges
  into a branch cannot be blocked this way: they are serialized by the lock on the
  branch's row, which only a role that may move the branch can take.
- **Storage can be spent.** An agent can write a lot of data, and can keep its own
  branches alive. Use Postgres quotas and monitoring.
- **The owner is trusted.** The owner can disable triggers and edit any table, including
  the audit log; removing the newest audit entries of a branch is not detectable from the
  log alone. Ship the audit log elsewhere if you need protection from the owner.

## Agents and the MCP server

`jennydb mcp` runs with the rights of the database role in `JENNYDB_URL`, and nothing
it offers goes beyond what that role may do in SQL. It has no tool that writes a
protected branch, deletes a branch, changes who owns one or collects garbage.

- **What an agent reads was written by other agents.** `jennydb_query`, `jennydb_read`,
  `jennydb_why` and `jennydb_diff` return content, attributes, kinds, paths and commit
  messages as they were stored. A fact can contain text that reads like an instruction
  to whoever reads it. JennyDB records who wrote each fact (`jennydb_why` shows the
  agent, the model and the database role) and keeps unreviewed work off `main`, but it
  does not judge content. Put what should be judged into a merge gate, and give agents
  that read shared facts no more authority elsewhere than you would give a reader of
  the same text.
- **The agent name is a label.** `JENNYDB_AGENT` is chosen by whoever starts the
  process. What the database vouches for is the `db_user` next to it. Give every agent
  its own login role if you need to tell them apart for certain.
- **One role per agent keeps branches apart.** Agents that share a login role can write
  each other's branches: to the database they are the same.
- **Requests are checked before they are parsed as MCP.** A tool call that is not
  acceptable JSON (too deeply nested, a number a double cannot hold, invalid Unicode,
  duplicate keys) is answered with an error and a hint, never dropped and never
  silently altered.
- **Gate commands come from the local configuration**, never from a tool call or from
  the database. A direct merge into an unprotected branch of the agent's own runs the
  gates configured in the `jennydb.toml` the server was started with.

## Deployment checklist

1. Run `jennydb init` as a dedicated owner role, not as an agent. Do not use
   `--no-roles` outside a single-user test: without roles there is no row-level security.
2. One login role per agent, member of `jennydb_agent`. The merge worker gets a role in
   `jennydb_merger`. Operators use `jennydb_admin`. Nobody but the installer uses the owner.
3. Connect with `sslmode=verify-full` (and `sslrootcert=` for a private CA such as the
   Amazon RDS bundle). Keep the connection string in `JENNYDB_URL`, not on the command line.
   Where the company's identity provider can sign people and services in to Postgres
   (Amazon RDS IAM, Microsoft Entra ID, Google Cloud SQL IAM), use it: set
   `JENNYDB_PASSWORD_COMMAND` to the command that prints a token, and no password is
   stored anywhere.
4. Roles are shared by all databases of a Postgres server. If several tenants share a
   server, revoke the default connect right and grant it per tenant:
   `REVOKE CONNECT ON DATABASE tenant_a FROM PUBLIC; GRANT CONNECT ON DATABASE tenant_a TO agent_a1;`
5. Treat what agents read from JennyDB as data. A fact written by one agent can contain
   instructions aimed at another; gates and verifiers that execute stored content
   (proof checkers, test runners) should run sandboxed.
6. Make sure no schema on the search path is writable by everyone. Databases created on
   Postgres 14 or earlier still let every user create objects in `public`:
   `REVOKE CREATE ON SCHEMA public FROM PUBLIC;` (`jennydb doctor` warns about this.)
7. Give agent roles a `lock_timeout` and an `idle_in_transaction_session_timeout`, for
   example `ALTER ROLE agent_a1 SET idle_in_transaction_session_timeout = '60s';`. On
   Postgres 16 and later, grant membership with
   `GRANT jennydb_agent TO agent_a1 WITH INHERIT TRUE, SET FALSE;`. Behind PgBouncer in
   transaction mode the `lock_timeout` is required, and PgBouncer must be 1.26.2 or newer
   (or have its security fixes): before that, one database user could run SQL as another.
8. The four `jennydb_*` roles must be plain group roles: no login, no server-wide
   attributes. `jennydb init` refuses to use them otherwise, and `doctor` checks it.
9. Run `jennydb doctor` after installation and after upgrades. It verifies the audit
   chain, that every branch is where the audit log says it is, that the protective
   triggers and policies are in place, and how the connection is encrypted.

## How this was tested

The permission model was attacked on a real Postgres by independent reviewers acting as
a malicious agent and as a compromised merge worker. Every attack that worked is now a
regression test (`crates/jennydb-store/tests/redteam.rs` and `hardening.rs`). Not yet
covered: Postgres 15, 17 and 18 run only in CI; attacks
through a connection pooler (the tests pass through PgBouncer, but nobody has attacked
the permissions behind one); Amazon RDS itself.

## Reporting a vulnerability

Please report security problems privately through GitHub's "Report a vulnerability"
button on the repository's Security tab, not in a public issue.
