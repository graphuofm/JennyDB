# Benchmarks

Measured on 2026-12-08 with the tool in `crates/jennydb-bench`, on JennyDB 0.1.0
before its first release, unless a section says otherwise. One machine, one run of each workload; these are not
averages over repeated runs, so read small differences as noise.

| Goal | Target | Measured | |
|---|---|---|---|
| Storage reduction on real agent trajectories | ≥ 10× | 16× to 89×, depending on how much context each step repeats | met, with the caveats below |
| 1000-step search tree | runs to the end | 1000 of 1000 steps, 22.6 s | met |
| Creating a branch with 10 000 branches alive | p99 < 10 ms | p99 4.2 ms | met |
| 1000 concurrent writers × 1000 nodes | nothing lost, nothing stored twice | 1 000 000 of 1 000 000 nodes present, 0 duplicate objects, 27 000 nodes/s | met |
| From an empty virtualenv to the first commit | ≤ 5 minutes | 1.6 s with a wheel already built | not measurable as stated: see below |

## Setup

| | |
|---|---|
| CPU | Intel Core i9-13900K (32 threads) |
| Memory | 62 GB |
| Disk | Samsung PM9A1 NVMe |
| OS | Ubuntu 22.04.5, Linux 6.5 |
| Postgres | 16.2, on the same machine, over a Unix socket |
| Postgres configuration | defaults: `shared_buffers = 128MB`, `fsync = on`, `synchronous_commit = on`, `max_wal_size = 1GB`, `work_mem = 4MB` |
| JennyDB | release build, Rust 1.100.1, connection pool of 8 |

Client and server shared the machine, so there is no network latency in any number
here. Against a database in another availability zone, expect every round trip to cost
what your network costs. Postgres was not tuned.

Each workload ran against a new, empty database.

## Storage reduction

**Data.** The agent sessions in which JennyDB itself was written: one main coding-agent
session and four sub-agent sessions, 1707 messages (user turns, model turns with tool
calls, tool results), 8.8 MB as JSON. One agent framework, one project. The transcripts
are not in the repository.

**Method.** An agent framework that checkpoints its state stores, at every step, the
context the model saw at that step. We reproduce that: for each message, one node
holding the JSON array of the most recent messages that fit in a window of W bytes.
"Raw" is the total size of these snapshots, which is what would be written without
deduplication. "Stored" is `stats().stored_bytes`: the compressed size of the objects
JennyDB kept. "On disk" is what Postgres reports for the database minus the size of an
empty JennyDB database (8.3 MB), so it includes indexes, query tables and row overhead.

```sh
jennydb-bench dedup --field message --window-bytes 400000 main.jsonl sub1.jsonl ...
```

| Window | Raw | Stored | Reduction | On disk | Reduction on disk | Write speed |
|---|---|---|---|---|---|---|
| 100 kB | 151 MB | 9.4 MB | 16× | 18.6 MB | 8× | 105 MB/s |
| 200 kB | 311 MB | 13.0 MB | 24× | 26.5 MB | 12× | 119 MB/s |
| 400 kB | 617 MB | 13.7 MB | 45× | 36.2 MB | 17× | 136 MB/s |
| 800 kB | 1180 MB | 13.2 MB | 89× | 48.4 MB | 24× | 142 MB/s |

**What this does and does not show.**

- The reduction comes from repetition. A snapshot repeats almost everything the
  previous snapshot held; JennyDB stores each long string once and the changed part of
  each snapshot. The more context a step repeats, the larger the factor, which is why
  it grows with the window.
- Without repetition there is little to gain. Storing each of the 1707 messages once,
  as its own node (`--mode records`), takes 3.8 MB for 8.8 MB of JSON (2.3×, from
  compression), and 7.5 MB on disk (1.2×).
- The on-disk factor is lower than the stored-bytes factor, because every snapshot
  also costs rows in the query tables. At a 100 kB window it is 8×, below the target.
- This is one data set. Trajectories from other frameworks will differ.

## Search tree

1000 steps. Each step picks a random existing branch, creates a new branch from it,
writes ten nodes (each derived from the one before) in one commit, lists the nodes
visible on the new branch (`nodes_at`), and deletes the branch with probability 0.3.

```sh
jennydb-bench tree --steps 1000
```

| | |
|---|---|
| Steps completed | 1000 of 1000 |
| Total time | 22.6 s |
| Per step | p50 22.5 ms, p99 33.6 ms, max 58.7 ms |
| Time by phase | branch 3.4 s, write and commit 9.2 s, evaluate 9.0 s, prune 0.9 s |
| At the end | 721 branches alive, 280 pruned, 10 000 nodes, deepest branch shows 140 nodes |

Every evaluation checked that the branch showed exactly the nodes of its own line of
ancestors (a multiple of ten); none failed.

## Creating a branch

10 000 branches were created (eight at a time, 7.8 s), then 1000 more one after the
other, each timed. A branch is one row; creating one costs the same whatever the size
of the history it starts from.

```sh
jennydb-bench branches --count 10000 --samples 1000
```

| | p50 | p95 | p99 | max |
|---|---|---|---|---|
| With 10 202 branches alive | 3.5 ms | 4.0 ms | 4.2 ms | 10.3 ms |
| On an empty database | 3.4 ms | 3.6 ms | 3.8 ms | 4.5 ms |

Most of this time is the commit being flushed to disk (`synchronous_commit = on`).

## Concurrent writers

1000 writers at once, each on its own branch, each writing 1000 distinct nodes in
commits of 100. Every commit also includes one node that is identical for all writers,
so the same object arrives over many connections at the same moment.

```sh
jennydb-bench writers --writers 1000 --nodes 1000 --batch 100
```

| | |
|---|---|
| Time | 37.0 s |
| Throughput | 27 043 nodes/s, 270 commits/s |
| Nodes expected / present | 1 000 000 / 1 000 000 |
| Branches showing anything but their own 1000 nodes and the shared one | 0 of 1000 |
| Copies of the node every writer wrote | 1 |
| Objects / distinct object ids | 2 010 003 / 2 010 003 |
| Commits expected / present | 10 001 / 10 001 |
| Commit latency as seen by a writer | p50 3.6 s, p99 5.0 s |
| Database size afterwards | 1.78 GB |

The latency is queueing: 1000 writers share one process and its pool of 8 connections,
so each commit waits its turn. Separate processes, or a larger pool, trade that for
more Postgres connections. Throughput is what the eight connections sustain.

## Reading a long history

Measured on 2026-12-22 on the same machine, Postgres 19 with default settings, warm
cache, while other jobs were running: identical runs differed by up to two or three
times. Each commit adds two facts; 70 % set a path and 5 % retract a fact. "Linear" is
one line of commits; "merged" is branches of three commits merged one by one. Medians in
milliseconds of one `jennydb_query` listing (20 facts, the total, and their paths).

| Commits | Linear, before 0.1.4 | Linear, 0.1.4 | Merged, before 0.1.4 | Merged, 0.1.4 |
|---|---|---|---|---|
| 100 | 5–10 | 1.5–2.5 | 4–7 | 1.5–2.5 |
| 1 000 | 195–235 | 4–7 | 48–60 | 4–6 |
| 2 000 | 716–867 | 9 | 160–195 | 8 |
| 2 600 | 1217–1488 | 10–12 | 35–42 | 8–14 |
| 10 000 | 175–400 | 46–58 | 132–162 | 36–69 |
| 50 000 | 1330–3787 | 382–976 | 1076–1633 | 302–429 |

The cost still grows with the history of the branch that is read. It does not depend on
how many other branches the database holds.

```sh
jennydb-bench history-load --shape linear --commits 2000
jennydb-bench history-read h/1000 head
```

## Time to the first commit

The goal is "from `pip install jennydb` to the first commit in five minutes".
JennyDB is not on PyPI, so that cannot be measured yet. What can be: with a wheel
already built, creating a virtualenv, installing the wheel and making the first commit
against an initialized database took 1.6 s. The wheel has no Python dependencies. The
download, and `jennydb init` by whoever administers the database, come on top.

## Reproducing

```sh
cargo build --release -p jennydb-bench
export JENNYDB_URL='postgresql://...'     # a database for this run only; the tool runs init
./target/release/jennydb-bench tree --steps 1000
```

Each command prints one JSON object with its measurements. `dedup` takes any JSON Lines
files in which each line is one step of a trajectory (`--field` picks a field of each
line, for transcripts that wrap the message).
