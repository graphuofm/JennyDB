//! `history`: how reads slow down as the history behind a ref grows.
//!
//! `history-load` builds one history of N commits, `history-read` times the reads on it.
//! Commits are real (encoded and hashed as SPEC section 4 says) but inserted in batches
//! by the schema owner, because 50 000 of them one by one would take minutes.

use std::time::{Duration, Instant};

use jennydb_core::commit::Commit;
use jennydb_core::compress::compress;
use jennydb_core::{NodeInput, ObjectId, ObjectType, object_id, prepare_node};
use jennydb_store::{NodeFilter, Store};
use serde_json::{Value, json};

use crate::{Result, Rng, fail, ms};

const BATCH: usize = 20;
/// Refs `h/<n>` are left at the main line commit that has about n commits behind it.
const MARKS: [usize; 4] = [100, 1000, 10_000, 50_000];

fn pg(e: impl std::error::Error) -> jennydb_core::Error {
    fail(format_args!(
        "{e} {:?}",
        e.source().map(ToString::to_string)
    ))
}

struct Loader<'a> {
    store: &'a Store,
    rng: Rng,
    nodes: Vec<ObjectId>,
    paths: Vec<String>,
    pending: Vec<(ObjectId, Commit)>,
    pending_nodes: Vec<jennydb_core::PreparedNode>,
    made: usize,
}

impl Loader<'_> {
    /// One commit: two new facts, 70% of the commits name one with a path, 40% of those
    /// replace the fact at an existing path, 5% retract an old fact.
    fn facts(&mut self, parent: (ObjectId, u64)) -> Result<(ObjectId, u64)> {
        let i = self.made;
        let mut adds = Vec::new();
        for k in 0..2 {
            let r = self.rng.next();
            let content = format!(
                "Fact {i}.{k}: measured value {r} for configuration {}. {}",
                r % 977,
                "The result holds under the assumptions listed in the plan. ".repeat(4)
            );
            let attrs = json!({ "verified": r.is_multiple_of(3), "topic": format!("t{}", r % 50) })
                .to_string();
            let from: Vec<ObjectId> = match self.nodes.len() {
                0 => vec![],
                n if r.is_multiple_of(2) => vec![self.nodes[(self.rng.next() as usize) % n]],
                _ => vec![],
            };
            let node = prepare_node(&NodeInput {
                content: Some(content.as_bytes()),
                content_type: Some("text/plain"),
                attrs: Some(&attrs),
                derived_from: &from,
                ..NodeInput::new(["fact", "lemma", "result", "decision"][(r % 4) as usize])
            })?;
            adds.push(node.id);
            self.pending_nodes.push(node);
        }
        let mut paths = Vec::new();
        if self.rng.next() % 100 < 70 {
            let path = if !self.paths.is_empty() && self.rng.next() % 100 < 40 {
                self.paths[(self.rng.next() as usize) % self.paths.len()].clone()
            } else {
                let p = format!("area{}/item-{i}", self.rng.next() % 20);
                self.paths.push(p.clone());
                p
            };
            paths.push((
                path,
                (!self.rng.next().is_multiple_of(50)).then_some(adds[0]),
            ));
        }
        let mut retracts = Vec::new();
        if !self.nodes.is_empty() && self.rng.next() % 100 < 5 {
            retracts.push(self.nodes[(self.rng.next() as usize) % self.nodes.len()]);
        }
        self.nodes.extend(&adds);
        self.push(vec![parent], adds, retracts, paths)
    }

    fn push(
        &mut self,
        parents: Vec<(ObjectId, u64)>,
        adds: Vec<ObjectId>,
        retracts: Vec<ObjectId>,
        paths: Vec<(String, Option<ObjectId>)>,
    ) -> Result<(ObjectId, u64)> {
        let generation = parents.iter().map(|p| p.1).max().unwrap_or(0) + 1;
        let commit = Commit {
            parents: parents.iter().map(|p| p.0).collect(),
            adds,
            retracts,
            paths,
            author: "bench".to_owned(),
            message: Some(format!("step {}", self.made)),
            created_at: 1_790_000_000_000 + self.made as u64 * 1000,
            generation,
            idempotency_key: None,
        }
        .canonical()?;
        let id = object_id(ObjectType::Commit, &commit.encode()?);
        self.pending.push((id, commit));
        self.made += 1;
        Ok((id, generation))
    }

    async fn flush(&mut self) -> Result<()> {
        self.store.write_nodes(&self.pending_nodes).await?;
        self.pending_nodes.clear();
        let mut client = self.store.connection().await?;
        let tx = client.transaction().await.map_err(pg)?;
        for (id, c) in self.pending.drain(..) {
            let id = id.as_bytes().as_slice();
            let body = c.encode()?;
            let (codec, data) = compress(&body);
            tx.execute(
                "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ($1::bytea, 4, $2, $3, $4)",
                &[&id, &codec.number(), &(body.len() as i32), &&*data],
            ).await.map_err(pg)?;
            tx.execute(
                "INSERT INTO jennydb.commits (id, author, message, generation, created_at) \
                 VALUES ($1::bytea, $2, $3, $4, 'epoch'::timestamptz + $5 * interval '1 millisecond')",
                &[&id, &c.author, &c.message, &(c.generation as i64), &(c.created_at as f64)],
            ).await.map_err(pg)?;
            let bytes =
                |v: &[ObjectId]| v.iter().map(|i| i.as_bytes().to_vec()).collect::<Vec<_>>();
            tx.execute(
                "INSERT INTO jennydb.commit_parents (commit_id, ord, parent_id) \
                 SELECT $1::bytea, t.ord - 1, t.id FROM unnest($2::bytea[]) WITH ORDINALITY AS t(id, ord)",
                &[&id, &bytes(&c.parents)],
            ).await.map_err(pg)?;
            if !c.adds.is_empty() {
                tx.execute(
                    "INSERT INTO jennydb.commit_adds (commit_id, node_id) SELECT $1::bytea, t.id FROM unnest($2::bytea[]) AS t(id)",
                    &[&id, &bytes(&c.adds)],
                ).await.map_err(pg)?;
                tx.execute(
                    "INSERT INTO jennydb.attestations (node_id, commit_id, agent) SELECT t.id, $1::bytea, 'bench' FROM unnest($2::bytea[]) AS t(id)",
                    &[&id, &bytes(&c.adds)],
                ).await.map_err(pg)?;
            }
            if !c.retracts.is_empty() {
                tx.execute(
                    "INSERT INTO jennydb.commit_retracts (commit_id, node_id) SELECT $1::bytea, t.id FROM unnest($2::bytea[]) AS t(id)",
                    &[&id, &bytes(&c.retracts)],
                ).await.map_err(pg)?;
            }
            for (path, node) in &c.paths {
                tx.execute(
                    "INSERT INTO jennydb.commit_paths (commit_id, path, node_id) VALUES ($1::bytea, $2, $3::bytea)",
                    &[&id, path, &node.as_ref().map(|n| n.as_bytes().as_slice())],
                ).await.map_err(pg)?;
            }
        }
        tx.commit().await.map_err(pg)?;
        Ok(())
    }

    async fn mark(&self, name: &str, id: &ObjectId) -> Result<()> {
        let client = self.store.connection().await?;
        client
            .execute(
                "INSERT INTO jennydb.refs (name, commit_id) VALUES ($1, $2::bytea) \
                 ON CONFLICT (name) DO UPDATE SET commit_id = excluded.commit_id",
                &[&name, &id.as_bytes().as_slice()],
            )
            .await
            .map_err(pg)?;
        Ok(())
    }
}

/// `linear`: one line of commits. `merged`: branches of three commits, started up to
/// eight merges ago (agents working side by side), each merged into the main line.
pub async fn load(store: &Store, shape: &str, commits: usize) -> Result<Value> {
    let started = Instant::now();
    let root = store.resolve_commit("main").await?;
    let mut l = Loader {
        store,
        rng: Rng(0x5eed_1234_5678_9abc),
        nodes: vec![],
        paths: vec![],
        pending: vec![],
        pending_nodes: vec![],
        made: 0,
    };
    let mut line = vec![(root, 0u64)];
    let mut marks = MARKS.iter().copied().filter(|m| *m <= commits).peekable();
    while l.made < commits {
        let head = *line.last().unwrap_or(&(root, 0));
        let next = if shape == "linear" {
            l.facts(head)?
        } else {
            let back = (l.rng.next() as usize) % line.len().min(8);
            let mut tip = line[line.len() - 1 - back];
            for _ in 0..3 {
                tip = l.facts(tip)?;
            }
            l.push(vec![head, tip], vec![], vec![], vec![])?
        };
        line.push(next);
        if l.pending.len() >= BATCH {
            l.flush().await?;
        }
        if let Some(m) = marks.next_if(|m| *m <= l.made) {
            l.flush().await?;
            l.mark(&format!("h/{m}"), &next.0).await?;
        }
    }
    l.flush().await?;
    let head = line[line.len() - 1].0;
    l.mark("head", &head).await?;
    Ok(
        json!({ "benchmark": "history-load", "shape": shape, "commits": l.made,
        "seconds": started.elapsed().as_secs_f64().round() }),
    )
}

/// Median, minimum and maximum of up to `reps` runs, stopping after about `budget`.
macro_rules! timed {
    ($reps:expr, $budget:expr, $run:expr) => {{
        let started = Instant::now();
        let mut times: Vec<Duration> = Vec::new();
        let _ = $run; // warm the cache; not counted
        while times.len() < $reps && (times.len() < 3 || started.elapsed() < $budget) {
            let t = Instant::now();
            let _ = $run;
            times.push(t.elapsed());
        }
        times.sort();
        json!({ "median_ms": ms(times[times.len() / 2]), "min_ms": ms(times[0]),
                "max_ms": ms(times[times.len() - 1]), "runs": times.len() })
    }};
}

pub async fn read(store: &Store, refs: &[String], reps: usize, budget: u64) -> Result<Value> {
    let budget = Duration::from_secs(budget);
    let mut out = Vec::new();
    for r in refs {
        let client = store.connection().await?;
        let count = async |what: &str| -> Result<i64> {
            let sql = format!("SELECT count(*) FROM jennydb.{what}");
            Ok(client.query_one(&sql, &[r]).await.map_err(pg)?.get(0))
        };
        let anc = count("ancestors(jennydb.resolve($1))").await?;
        let visible = count("nodes_at($1)").await?;
        let paths = count("paths_at($1)").await?;
        let t_anc = timed!(reps, budget, count("ancestors(jennydb.resolve($1))").await?);
        let t_nodes = timed!(reps, budget, count("nodes_at($1)").await?);
        let t_paths = timed!(reps, budget, count("paths_at($1)").await?);
        // The call that jennydb_query makes with its defaults (20 items, current only).
        let filter = NodeFilter {
            exclude_replaced: true,
            ..NodeFilter::default()
        };
        let total = store.count_nodes(r, &filter).await?;
        let listing = timed!(reps, budget, store.listing(r, &filter, 20, None).await?);
        let row = json!({ "ref": r, "ancestors": anc, "visible": visible, "paths": paths, "current": total,
            "ancestors_ms": t_anc, "nodes_at_ms": t_nodes, "paths_at_ms": t_paths, "listing_ms": listing });
        eprintln!("{row}");
        out.push(row);
    }
    Ok(json!({ "benchmark": "history-read", "refs": out }))
}
