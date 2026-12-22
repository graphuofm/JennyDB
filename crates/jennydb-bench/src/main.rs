//! JennyDB benchmarks (SPEC 13.3).
//!
//! Four workloads, each against a database of its own (the tool runs `init` on it):
//!
//! - `dedup`: agent trajectories as per-step context snapshots; raw bytes against
//!   stored bytes.
//! - `tree`: a search tree in the manner of MCTS; every step branches from an existing
//!   branch, writes, evaluates and sometimes prunes.
//! - `branches`: the latency of creating a branch while many branches are alive.
//! - `writers`: many concurrent writers; nothing lost, nothing stored twice.
//!
//! Every command prints one JSON object with its measurements on standard output and a
//! short summary on standard error. The numbers published in `docs/benchmarks.md` come
//! from this tool.

mod history;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use jennydb_core::{Error, ErrorCode, NodeInput, ObjectId, PreparedNode, prepare_node};
use jennydb_store::{CommitRequest, Identity, InitOptions, NodeFilter, Store};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "jennydb-bench", about = "JennyDB benchmarks")]
struct Cli {
    /// Postgres connection string of a database to use for this benchmark alone.
    #[arg(long, env = "JENNYDB_URL", hide_env_values = true)]
    url: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Store agent trajectories and compare raw bytes with stored bytes.
    Dedup {
        /// JSON Lines files, one trajectory each: every line is one step record.
        #[arg(required = true)]
        trajectories: Vec<PathBuf>,
        /// Use this field of each line as the record and skip lines without it (for
        /// transcripts whose lines wrap the message, such as `message`).
        #[arg(long)]
        field: Option<String>,
        /// The context window: a snapshot holds the most recent records that fit in
        /// this many bytes.
        #[arg(long, default_value_t = 400_000)]
        window_bytes: usize,
        /// `snapshots`: one node per step holding the context at that step, which is
        /// what a checkpointing agent framework persists. `records`: one node per
        /// record, each stored once.
        #[arg(long, default_value = "snapshots")]
        mode: String,
    },
    /// A search tree: branch, write 10 nodes, evaluate, prune.
    Tree {
        #[arg(long, default_value_t = 1000)]
        steps: usize,
        /// Percentage of new branches that are pruned after evaluation.
        #[arg(long, default_value_t = 30)]
        prune_percent: u64,
    },
    /// Latency of creating a branch while `count` branches exist.
    Branches {
        #[arg(long, default_value_t = 10_000)]
        count: usize,
        #[arg(long, default_value_t = 1000)]
        samples: usize,
    },
    /// Concurrent writers, each on its own branch.
    Writers {
        #[arg(long, default_value_t = 1000)]
        writers: usize,
        /// Nodes written by each writer.
        #[arg(long, default_value_t = 1000)]
        nodes: usize,
        /// Nodes per commit.
        #[arg(long, default_value_t = 100)]
        batch: usize,
    },
    /// Build a history of many commits (`linear` or `merged`) for `history-read`.
    HistoryLoad {
        #[arg(long)]
        shape: String,
        #[arg(long)]
        commits: usize,
    },
    /// Time the reads of a ref.
    HistoryRead {
        #[arg(required = true)]
        refs: Vec<String>,
        #[arg(long, default_value_t = 11)]
        reps: usize,
        /// Seconds after which a case stops repeating (at least three runs).
        #[arg(long, default_value_t = 8)]
        budget: u64,
    },
}

type Result<T> = std::result::Result<T, Error>;

fn fail(what: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorCode::Internal,
        format!("{what}."),
        "This is a benchmark failure, not a user error.",
    )
}

/// xorshift64*: a fixed sequence, so runs are comparable.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1_000_000.0).round() / 1000.0
}

/// p50, p95, p99 and the maximum of some durations, in milliseconds.
fn percentiles(samples: &mut [Duration]) -> Value {
    samples.sort();
    let at = |q: f64| {
        let index = ((samples.len() as f64 * q).ceil() as usize).clamp(1, samples.len()) - 1;
        ms(samples[index])
    };
    if samples.is_empty() {
        return Value::Null;
    }
    json!({ "p50_ms": at(0.50), "p95_ms": at(0.95), "p99_ms": at(0.99), "max_ms": at(1.0) })
}

fn who(agent: &str) -> Identity {
    Identity {
        agent: agent.to_owned(),
        model: Some("bench".to_owned()),
        session: None,
    }
}

async fn write_and_commit(
    store: &Store,
    who: &Identity,
    branch: &str,
    nodes: &[PreparedNode],
) -> Result<()> {
    store.write_nodes(nodes).await?;
    let adds: Vec<ObjectId> = nodes.iter().map(|n| n.id).collect();
    store
        .commit(
            who,
            &CommitRequest {
                branch,
                adds: &adds,
                ..Default::default()
            },
        )
        .await?;
    Ok(())
}

async fn server_version(store: &Store) -> Result<String> {
    let client = store.connection().await?;
    let row = client
        .query_one("SHOW server_version", &[])
        .await
        .map_err(fail)?;
    Ok(row.get(0))
}

async fn count(store: &Store, sql: &str) -> Result<i64> {
    let client = store.connection().await?;
    let row = client.query_one(sql, &[]).await.map_err(fail)?;
    Ok(row.get(0))
}

// ---------------------------------------------------------------------------------------
// dedup
// ---------------------------------------------------------------------------------------

/// The records of one trajectory, as compact JSON text.
fn read_trajectory(path: &PathBuf, field: Option<&str>) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| fail(format_args!("cannot read {} ({e})", path.display())))?;
    let mut records = Vec::new();
    for (number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).map_err(|e| {
            fail(format_args!(
                "{} line {}: not JSON ({e})",
                path.display(),
                number + 1
            ))
        })?;
        let record = match field {
            None => value,
            Some(field) => match value.get(field) {
                Some(inner) if inner.is_object() || inner.is_array() => inner.clone(),
                _ => continue,
            },
        };
        records.push(record.to_string());
    }
    Ok(records)
}

async fn dedup(
    store: &Store,
    trajectories: &[PathBuf],
    field: Option<&str>,
    window_bytes: usize,
    mode: &str,
) -> Result<Value> {
    if !["snapshots", "records"].contains(&mode) {
        return Err(fail("--mode must be snapshots or records"));
    }
    let who = who("bench-dedup");
    let before = store.stats().await?;
    let started = Instant::now();
    let (mut raw_bytes, mut nodes_written, mut records_total) = (0u64, 0u64, 0u64);
    let mut largest = 0usize;

    for (index, path) in trajectories.iter().enumerate() {
        let records = read_trajectory(path, field)?;
        records_total += records.len() as u64;
        let branch = format!("bench/dedup/t{index}");
        store.create_branch(&branch, "main", None).await?;

        // The window: the most recent records, as many as fit.
        let mut window: VecDeque<&str> = VecDeque::new();
        let mut window_size = 0usize;
        let mut batch: Vec<PreparedNode> = Vec::new();
        let mut batch_bytes = 0usize;
        for record in &records {
            let content: Vec<u8> = if mode == "records" {
                record.clone().into_bytes()
            } else {
                window.push_back(record);
                window_size += record.len() + 1;
                while window_size > window_bytes && window.len() > 1 {
                    window_size -= window.pop_front().map_or(0, |r| r.len() + 1);
                }
                let mut snapshot = String::with_capacity(window_size + 2);
                snapshot.push('[');
                for (i, r) in window.iter().enumerate() {
                    if i > 0 {
                        snapshot.push(',');
                    }
                    snapshot.push_str(r);
                }
                snapshot.push(']');
                snapshot.into_bytes()
            };
            raw_bytes += content.len() as u64;
            largest = largest.max(content.len());
            let kind = if mode == "records" {
                "record"
            } else {
                "context"
            };
            let node = prepare_node(&NodeInput {
                content: Some(&content),
                content_type: Some("application/json"),
                ..NodeInput::new(kind)
            })?;
            batch_bytes += content.len();
            batch.push(node);
            if batch.len() >= 100 || batch_bytes >= 32 << 20 {
                write_and_commit(store, &who, &branch, &batch).await?;
                nodes_written += batch.len() as u64;
                batch.clear();
                batch_bytes = 0;
            }
        }
        if !batch.is_empty() {
            write_and_commit(store, &who, &branch, &batch).await?;
            nodes_written += batch.len() as u64;
        }
    }

    let elapsed = started.elapsed();
    let after = store.stats().await?;
    let stored = after.stored_bytes - before.stored_bytes;
    let ratio = raw_bytes as f64 / stored.max(1) as f64;
    eprintln!(
        "dedup ({mode}): {records_total} records, {nodes_written} nodes, raw {raw_bytes} bytes, \
         stored {stored} bytes, {ratio:.1}x, {:.1} s",
        elapsed.as_secs_f64()
    );
    Ok(json!({
        "benchmark": "dedup",
        "mode": mode,
        "trajectories": trajectories.len(),
        "records": records_total,
        "nodes_written": nodes_written,
        "distinct_nodes": after.nodes - before.nodes,
        "window_bytes": window_bytes,
        "largest_node_bytes": largest,
        "raw_bytes": raw_bytes,
        "stored_bytes": stored,
        "reduction": (ratio * 100.0).round() / 100.0,
        "seconds": (elapsed.as_secs_f64() * 100.0).round() / 100.0,
        "raw_mb_per_second": (raw_bytes as f64 / 1e6 / elapsed.as_secs_f64() * 10.0).round() / 10.0,
    }))
}

// ---------------------------------------------------------------------------------------
// tree
// ---------------------------------------------------------------------------------------

async fn tree(store: &Store, steps: usize, prune_percent: u64) -> Result<Value> {
    let who = who("bench-tree");
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    store.create_branch("bench/tree/root", "main", None).await?;
    let mut live: Vec<String> = vec!["bench/tree/root".to_owned()];
    let (mut t_branch, mut t_write, mut t_eval, mut t_prune) = (
        Duration::ZERO,
        Duration::ZERO,
        Duration::ZERO,
        Duration::ZERO,
    );
    let mut step_times = Vec::with_capacity(steps);
    let (mut pruned, mut deepest) = (0usize, 0usize);
    let started = Instant::now();

    for step in 0..steps {
        let step_started = Instant::now();
        let parent = live[(rng.next() % live.len() as u64) as usize].clone();
        let name = format!("bench/tree/n{step}");

        let t = Instant::now();
        store.create_branch(&name, &parent, None).await?;
        t_branch += t.elapsed();

        // Ten nodes, each derived from the one before: a line of reasoning.
        let t = Instant::now();
        let mut nodes: Vec<PreparedNode> = Vec::with_capacity(10);
        for i in 0..10 {
            let content = json!({
                "step": step,
                "move": i,
                "state": format!("position after move {i} of expansion {step} from {parent}"),
                "value": (rng.next() % 1000) as f64 / 1000.0,
            })
            .to_string();
            let attrs = json!({ "step": step, "move": i }).to_string();
            let previous: Vec<ObjectId> = nodes.last().map(|n| n.id).into_iter().collect();
            nodes.push(prepare_node(&NodeInput {
                content: Some(content.as_bytes()),
                content_type: Some("application/json"),
                attrs: Some(&attrs),
                derived_from: &previous,
                ..NodeInput::new("state")
            })?);
        }
        write_and_commit(store, &who, &name, &nodes).await?;
        t_write += t.elapsed();

        // Evaluate: look at what is visible on the branch (nodes_at).
        let t = Instant::now();
        let filter = NodeFilter {
            kind: Some("state"),
            ..Default::default()
        };
        let mut visible = 0usize;
        let mut cursor: Option<String> = None;
        loop {
            let page = store.nodes(&name, &filter, 200, cursor.as_deref()).await?;
            visible += page.items.len();
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        t_eval += t.elapsed();
        if visible < 10 || !visible.is_multiple_of(10) {
            return Err(fail(format_args!(
                "branch {name} shows {visible} nodes, not a multiple of 10"
            )));
        }
        deepest = deepest.max(visible);

        if rng.next() % 100 < prune_percent {
            let t = Instant::now();
            store.delete_branch(&name).await?;
            t_prune += t.elapsed();
            pruned += 1;
        } else {
            live.push(name);
        }
        step_times.push(step_started.elapsed());
    }

    let total = started.elapsed();
    let stats = store.stats().await?;
    eprintln!(
        "tree: {steps} steps in {:.2} s, {} live branches, {pruned} pruned",
        total.as_secs_f64(),
        live.len()
    );
    Ok(json!({
        "benchmark": "tree",
        "steps": steps,
        "completed": step_times.len(),
        "seconds": (total.as_secs_f64() * 100.0).round() / 100.0,
        "step": percentiles(&mut step_times),
        "phase_seconds": {
            "branch": (t_branch.as_secs_f64() * 100.0).round() / 100.0,
            "write_and_commit": (t_write.as_secs_f64() * 100.0).round() / 100.0,
            "evaluate": (t_eval.as_secs_f64() * 100.0).round() / 100.0,
            "prune": (t_prune.as_secs_f64() * 100.0).round() / 100.0,
        },
        "live_branches": live.len(),
        "pruned_branches": pruned,
        "nodes": stats.nodes,
        "commits": stats.commits,
        "deepest_branch_nodes": deepest,
    }))
}

// ---------------------------------------------------------------------------------------
// branches
// ---------------------------------------------------------------------------------------

async fn sample_creates(store: &Store, prefix: &str, samples: usize) -> Result<Vec<Duration>> {
    let mut times = Vec::with_capacity(samples);
    for i in 0..samples {
        let name = format!("{prefix}/{i}");
        let t = Instant::now();
        let (_, created) = store.create_branch(&name, "main", Some(7)).await?;
        times.push(t.elapsed());
        if !created {
            return Err(fail(format_args!("{name} already existed")));
        }
    }
    Ok(times)
}

async fn branches(store: &Store, count: usize, samples: usize) -> Result<Value> {
    // main gets some history first, so that branches point at a real commit.
    let who = who("bench-branches");
    store.create_branch("bench/seed", "main", None).await?;
    let node = prepare_node(&NodeInput {
        content: Some(b"seed"),
        content_type: Some("text/plain"),
        ..NodeInput::new("note")
    })?;
    write_and_commit(store, &who, "bench/seed", std::slice::from_ref(&node)).await?;

    let mut baseline = sample_creates(store, "bench/baseline", samples.min(200)).await?;

    let started = Instant::now();
    let mut tasks = Vec::new();
    for worker in 0..8usize {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            for i in (worker..count).step_by(8) {
                store
                    .create_branch(
                        &format!("agents/a{}/task-{i}", i % 97),
                        "bench/seed",
                        Some(7),
                    )
                    .await?;
            }
            Ok::<(), Error>(())
        }));
    }
    for task in tasks {
        task.await.map_err(fail)??;
    }
    let fill = started.elapsed();
    let existing = count_refs(store).await?;

    let mut measured = sample_creates(store, "bench/measured", samples).await?;
    eprintln!(
        "branches: {existing} branches alive, create p99 {} ms",
        percentiles(&mut measured)["p99_ms"]
    );
    Ok(json!({
        "benchmark": "branches",
        "active_branches": existing,
        "fill_seconds": (fill.as_secs_f64() * 100.0).round() / 100.0,
        "samples": measured.len(),
        "create": percentiles(&mut measured),
        "create_on_empty_database": percentiles(&mut baseline),
    }))
}

async fn count_refs(store: &Store) -> Result<i64> {
    count(store, "SELECT count(*) FROM jennydb.refs").await
}

// ---------------------------------------------------------------------------------------
// writers
// ---------------------------------------------------------------------------------------

async fn writers(store: &Store, writers: usize, nodes: usize, batch: usize) -> Result<Value> {
    if writers == 0 || nodes == 0 || batch == 0 {
        return Err(fail("--writers, --nodes and --batch must be positive"));
    }
    // One node that every writer writes in every batch: the same object arriving from
    // many connections at once must end up stored exactly once.
    let shared = prepare_node(&NodeInput {
        content: Some(b"a fact every writer happens to produce"),
        content_type: Some("text/plain"),
        ..NodeInput::new("shared")
    })?;
    let started = Instant::now();
    let mut tasks = Vec::with_capacity(writers);
    for w in 0..writers {
        let store = store.clone();
        let shared = shared.clone();
        tasks.push(tokio::spawn(async move {
            let who = who(&format!("writer-{w}"));
            let branch = format!("agents/writer-{w}/work");
            store.create_branch(&branch, "main", None).await?;
            let mut commit_times = Vec::with_capacity(nodes.div_ceil(batch));
            let mut written = 0usize;
            while written < nodes {
                let take = batch.min(nodes - written);
                let mut prepared = Vec::with_capacity(take + 1);
                for i in written..written + take {
                    let content = format!("writer {w} produced result number {i} of its work");
                    let attrs = json!({ "writer": w, "i": i }).to_string();
                    prepared.push(prepare_node(&NodeInput {
                        content: Some(content.as_bytes()),
                        content_type: Some("text/plain"),
                        attrs: Some(&attrs),
                        ..NodeInput::new("result")
                    })?);
                }
                prepared.push(shared.clone());
                let t = Instant::now();
                write_and_commit(&store, &who, &branch, &prepared).await?;
                commit_times.push(t.elapsed());
                written += take;
            }
            Ok::<Vec<Duration>, Error>(commit_times)
        }));
    }
    let mut commit_times = Vec::new();
    for task in tasks {
        commit_times.extend(task.await.map_err(fail)??);
    }
    let elapsed = started.elapsed();

    // Nothing lost: every branch shows exactly its own nodes plus the shared one.
    let expected_per_branch = nodes as i64 + 1;
    let mut wrong = Vec::new();
    {
        let client = store.connection().await?;
        let statement = client
            .prepare("SELECT count(*) FROM jennydb.nodes_at($1)")
            .await
            .map_err(fail)?;
        for w in 0..writers {
            let branch = format!("agents/writer-{w}/work");
            let seen: i64 = client
                .query_one(&statement, &[&branch])
                .await
                .map_err(fail)?
                .get(0);
            if seen != expected_per_branch {
                wrong.push(json!({ "branch": branch, "visible": seen }));
            }
        }
    }
    let total_nodes = count(store, "SELECT count(*) FROM jennydb.nodes").await?;
    let result_nodes = count(
        store,
        "SELECT count(*) FROM jennydb.nodes WHERE kind = 'result'",
    )
    .await?;
    let shared_nodes = count(
        store,
        "SELECT count(*) FROM jennydb.nodes WHERE kind = 'shared'",
    )
    .await?;
    let objects = count(store, "SELECT count(*) FROM jennydb.objects").await?;
    let distinct_objects = count(store, "SELECT count(DISTINCT id) FROM jennydb.objects").await?;
    let commits = count(store, "SELECT count(*) FROM jennydb.commits").await?;
    let expected_nodes = (writers * nodes) as i64;
    let expected_commits = (writers * nodes.div_ceil(batch)) as i64 + 1;
    let ok = wrong.is_empty()
        && result_nodes == expected_nodes
        && shared_nodes == 1
        && objects == distinct_objects
        && commits == expected_commits;
    eprintln!(
        "writers: {writers} x {nodes} nodes in {:.1} s ({:.0} nodes/s), lost writes: {}, ok: {ok}",
        elapsed.as_secs_f64(),
        expected_nodes as f64 / elapsed.as_secs_f64(),
        expected_nodes - result_nodes
    );
    let report = json!({
        "benchmark": "writers",
        "writers": writers,
        "nodes_per_writer": nodes,
        "nodes_per_commit": batch,
        "seconds": (elapsed.as_secs_f64() * 100.0).round() / 100.0,
        "nodes_per_second": (expected_nodes as f64 / elapsed.as_secs_f64()).round(),
        "commits_per_second": ((expected_commits - 1) as f64 / elapsed.as_secs_f64()).round(),
        "commit": percentiles(&mut commit_times),
        "expected_nodes": expected_nodes,
        "stored_result_nodes": result_nodes,
        "lost_writes": expected_nodes - result_nodes,
        "copies_of_the_shared_node": shared_nodes,
        "nodes": total_nodes,
        "objects": objects,
        "duplicate_objects": objects - distinct_objects,
        "commits": commits,
        "expected_commits": expected_commits,
        "branches_with_wrong_content": wrong,
        "ok": ok,
    });
    if !ok {
        println!("{report}");
        return Err(fail("the writers benchmark found lost or duplicated data"));
    }
    Ok(report)
}

async fn run(cli: &Cli) -> Result<Value> {
    let store = Store::connect(&cli.url).await?;
    // Reads run on the schema as it is, so that migrations can be compared.
    if !matches!(cli.command, Command::HistoryRead { .. }) {
        store.init(InitOptions { no_roles: false }).await?;
    }
    let mut report = match &cli.command {
        Command::Dedup {
            trajectories,
            field,
            window_bytes,
            mode,
        } => dedup(&store, trajectories, field.as_deref(), *window_bytes, mode).await?,
        Command::Tree {
            steps,
            prune_percent,
        } => tree(&store, *steps, *prune_percent).await?,
        Command::Branches { count, samples } => branches(&store, *count, *samples).await?,
        Command::Writers {
            writers: n,
            nodes,
            batch,
        } => writers(&store, *n, *nodes, *batch).await?,
        Command::HistoryLoad { shape, commits } => history::load(&store, shape, *commits).await?,
        Command::HistoryRead { refs, reps, budget } => {
            history::read(&store, refs, *reps, *budget).await?
        }
    };
    report["postgres"] = Value::String(server_version(&store).await?);
    Ok(report)
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match run(&cli).await {
        Ok(report) => {
            println!("{report}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error[{}]: {}\n  hint: {}", e.code, e.message, e.hint);
            std::process::ExitCode::FAILURE
        }
    }
}
