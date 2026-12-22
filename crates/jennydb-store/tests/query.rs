//! T8: query functions and read methods, on a real Postgres.
//!
//! The acceptance test compares the SQL functions with a plain in-memory model of the
//! same history, on randomly generated histories that include merge commits.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use jennydb_store::core::id::to_hex;
use jennydb_store::core::{Commit, ErrorCode, NodeInput, ObjectId, PreparedNode, prepare_node};
use jennydb_store::testing::TestDb;
use jennydb_store::{CommitRequest, Identity, InitOptions, NodeFilter, Store};

async fn setup() -> Option<(TestDb, Store)> {
    let db = TestDb::create().await?;
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    Some((db, store))
}

fn who(agent: &str) -> Identity {
    Identity {
        agent: agent.to_owned(),
        model: None,
        session: None,
    }
}

fn text_node(kind: &str, text: &str, attrs: Option<&str>, from: &[ObjectId]) -> PreparedNode {
    prepare_node(&NodeInput {
        content: Some(text.as_bytes()),
        content_type: Some("text/plain"),
        attrs,
        derived_from: from,
        ..NodeInput::new(kind)
    })
    .unwrap()
}

/// A small deterministic random number generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn subset(&mut self, items: &[ObjectId], max: usize) -> Vec<ObjectId> {
        let n = self.below(max + 1);
        (0..n)
            .map(|_| items[self.below(items.len())])
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// The in-memory reference: one commit of the model history.
#[derive(Clone)]
struct ModelCommit {
    parents: Vec<ObjectId>,
    generation: u64,
    adds: Vec<ObjectId>,
    retracts: Vec<ObjectId>,
    paths: Vec<(String, Option<ObjectId>)>,
}

struct Model {
    commits: HashMap<ObjectId, ModelCommit>,
}

impl Model {
    fn ancestors(&self, c: ObjectId) -> BTreeSet<ObjectId> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![c];
        while let Some(id) = todo.pop() {
            if seen.insert(id) {
                todo.extend(&self.commits[&id].parents);
            }
        }
        seen
    }

    fn visible(&self, c: ObjectId) -> BTreeSet<ObjectId> {
        let anc = self.ancestors(c);
        let adds: BTreeSet<ObjectId> = anc
            .iter()
            .flat_map(|a| self.commits[a].adds.clone())
            .collect();
        let retracts: BTreeSet<ObjectId> = anc
            .iter()
            .flat_map(|a| self.commits[a].retracts.clone())
            .collect();
        adds.difference(&retracts).copied().collect()
    }

    /// Every path that an ancestor changed, with the value set by the winning commit:
    /// highest generation, then largest commit id.
    fn paths(&self, c: ObjectId) -> BTreeMap<String, Option<ObjectId>> {
        let mut winner: BTreeMap<String, ((u64, ObjectId), Option<ObjectId>)> = BTreeMap::new();
        for a in self.ancestors(c) {
            let commit = &self.commits[&a];
            for (path, node) in &commit.paths {
                let rank = (commit.generation, a);
                let entry = winner.entry(path.clone()).or_insert((rank, *node));
                if rank >= entry.0 {
                    *entry = (rank, *node);
                }
            }
        }
        winner.into_iter().map(|(p, (_, node))| (p, node)).collect()
    }

    fn log(&self, c: ObjectId, n: usize) -> Vec<ObjectId> {
        let mut all: Vec<(u64, ObjectId)> = self
            .ancestors(c)
            .into_iter()
            .map(|a| (self.commits[&a].generation, a))
            .collect();
        all.sort_by(|x, y| y.cmp(x));
        all.into_iter().take(n).map(|x| x.1).collect()
    }
}

/// Writes a commit with any parents directly (the store API cannot make merges yet).
async fn raw_commit(db: &TestDb, c: &ModelCommit, created_at: u64) -> ObjectId {
    let commit = Commit {
        parents: c.parents.clone(),
        adds: c.adds.clone(),
        retracts: c.retracts.clone(),
        paths: c.paths.clone(),
        author: "model".into(),
        message: None,
        created_at,
        generation: c.generation,
        idempotency_key: None,
    }
    .canonical()
    .unwrap();
    let body = commit.encode().unwrap();
    let id = commit.id().unwrap();
    let hex = |id: &ObjectId| format!("'\\x{id}'");
    let mut sql = format!(
        "BEGIN;
         INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ({i}, 4, 0, {len}, '\\x{body}');
         INSERT INTO jennydb.commits (id, author, generation, created_at) VALUES ({i}, 'model', {g}, to_timestamp({t}));",
        i = hex(&id),
        len = body.len(),
        body = to_hex(&body),
        g = commit.generation,
        t = created_at as f64 / 1000.0,
    );
    for (ord, parent) in commit.parents.iter().enumerate() {
        sql += &format!(
            "INSERT INTO jennydb.commit_parents VALUES ({}, {ord}, {});",
            hex(&id),
            hex(parent)
        );
    }
    for node in &commit.adds {
        sql += &format!(
            "INSERT INTO jennydb.commit_adds VALUES ({}, {});",
            hex(&id),
            hex(node)
        );
    }
    for node in &commit.retracts {
        sql += &format!(
            "INSERT INTO jennydb.commit_retracts VALUES ({}, {});",
            hex(&id),
            hex(node)
        );
    }
    for (path, node) in &commit.paths {
        let target = node.as_ref().map_or("NULL".to_owned(), hex);
        sql += &format!(
            "INSERT INTO jennydb.commit_paths VALUES ({}, '{path}', {target});",
            hex(&id)
        );
    }
    sql += "COMMIT;";
    db.admin_sql(&sql).await;
    id
}

async fn ids(db: &TestDb, sql: &str) -> Vec<ObjectId> {
    db.query(sql)
        .await
        .iter()
        .map(|r| ObjectId::from_slice(r.get::<_, &[u8]>(0)).unwrap())
        .collect()
}

#[tokio::test]
async fn sql_functions_agree_with_the_reference_model_on_random_histories() {
    // T8 acceptance.
    let Some((db, store)) = setup().await else {
        return;
    };
    let root = store.get_ref("main").await.unwrap().commit_id;
    let nodes: Vec<PreparedNode> = (0..30)
        .map(|i| text_node("fact", &format!("fact {i}"), None, &[]))
        .collect();
    store.write_nodes(&nodes).await.unwrap();
    let node_ids: Vec<ObjectId> = nodes.iter().map(|n| n.id).collect();
    let path_names = ["plan/current", "plan/next", "notes/summary", "a", "a/b"];

    let mut model = Model {
        commits: HashMap::new(),
    };
    model.commits.insert(
        root,
        ModelCommit {
            parents: vec![],
            generation: 0,
            adds: vec![],
            retracts: vec![],
            paths: vec![],
        },
    );
    let mut order = vec![root];
    let mut rng = Rng(0x5eed_1234_abcd_ef01);

    for i in 0..80u64 {
        // One parent usually; sometimes a merge of two or three earlier commits.
        let parent_count = match rng.below(10) {
            0 => 3,
            1 | 2 => 2,
            _ => 1,
        };
        let mut parents: Vec<ObjectId> = Vec::new();
        while parents.len() < parent_count.min(order.len()) {
            let candidate = order[rng.below(order.len())];
            if !parents.contains(&candidate) {
                parents.push(candidate);
            }
        }
        // Canonical order: the first parent stays first, the rest ascending.
        parents[1..].sort();
        let generation = parents
            .iter()
            .map(|p| model.commits[p].generation)
            .max()
            .unwrap()
            + 1;
        let adds = rng.subset(&node_ids, 4);
        let retracts: Vec<ObjectId> = rng
            .subset(&node_ids, 2)
            .into_iter()
            .filter(|r| !adds.contains(r))
            .collect();
        let mut paths: BTreeMap<String, Option<ObjectId>> = BTreeMap::new();
        for _ in 0..rng.below(3) {
            let target = if rng.below(4) == 0 {
                None
            } else {
                Some(node_ids[rng.below(node_ids.len())])
            };
            paths.insert(path_names[rng.below(path_names.len())].to_owned(), target);
        }
        let commit = ModelCommit {
            parents,
            generation,
            adds,
            retracts,
            paths: paths.into_iter().collect(),
        };
        let id = raw_commit(&db, &commit, 1_700_000_000_000 + i).await;
        model.commits.insert(id, commit);
        order.push(id);
    }

    // A few refs, so that names are exercised as well as ids.
    for (i, target) in [order[20], order[55], order[80]].iter().enumerate() {
        db.admin_sql(&format!(
            "INSERT INTO jennydb.refs (name, commit_id) VALUES ('model/b{i}', '\\x{target}')"
        ))
        .await;
    }
    let named: Vec<(String, ObjectId)> = vec![
        ("model/b0".into(), order[20]),
        ("model/b1".into(), order[55]),
        ("model/b2".into(), order[80]),
    ];

    for (i, c) in order.iter().enumerate() {
        // Every third commit by id prefix; the named ones by name; the rest by full id.
        let reference = match named.iter().find(|n| n.1 == *c) {
            Some((name, _)) => name.clone(),
            None if i % 3 == 0 => c.to_hex()[..16].to_owned(),
            None => c.to_hex(),
        };
        let anc: BTreeSet<ObjectId> = ids(
            &db,
            &format!("SELECT id FROM jennydb.ancestors(jennydb.resolve('{reference}'))"),
        )
        .await
        .into_iter()
        .collect();
        assert_eq!(anc, model.ancestors(*c), "ancestors of commit {i}");

        let visible: BTreeSet<ObjectId> = ids(
            &db,
            &format!("SELECT id::bytea FROM jennydb.nodes_at('{reference}')"),
        )
        .await
        .into_iter()
        .collect();
        assert_eq!(visible, model.visible(*c), "nodes_at commit {i}");

        let expected_paths = model.paths(*c);
        for path in path_names {
            let got = store.path(&reference, path).await.unwrap();
            assert_eq!(
                got,
                expected_paths.get(path).copied().flatten(),
                "path_at({i}, {path})"
            );
        }
        let set_paths: BTreeMap<String, ObjectId> = db
            .query(&format!(
                "SELECT path, node_id FROM jennydb.paths_at('{reference}')"
            ))
            .await
            .iter()
            .map(|r| {
                (
                    r.get(0),
                    ObjectId::from_slice(r.get::<_, &[u8]>(1)).unwrap(),
                )
            })
            .collect();
        let expected_set: BTreeMap<String, ObjectId> = expected_paths
            .iter()
            .filter_map(|(p, n)| n.map(|n| (p.clone(), n)))
            .collect();
        assert_eq!(set_paths, expected_set, "paths_at commit {i}");

        let log: Vec<ObjectId> = store
            .log(&reference, 7)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(log, model.log(*c, 7), "log of commit {i}");

        // The listing: every page, the total, and the paths of what it lists.
        let current: BTreeMap<String, ObjectId> = model
            .paths(*c)
            .into_iter()
            .filter_map(|(p, n)| Some((p, n?)))
            .collect();
        let named: BTreeSet<ObjectId> = current.values().copied().collect();
        let replaced: BTreeSet<ObjectId> = model
            .ancestors(*c)
            .iter()
            .flat_map(|a| model.commits[a].paths.clone())
            .filter_map(|(_, n)| n)
            .filter(|n| !named.contains(n))
            .collect();
        for exclude_replaced in [true, false] {
            let filter = NodeFilter {
                exclude_replaced,
                ..NodeFilter::default()
            };
            let mut expected = model.visible(*c);
            if exclude_replaced {
                expected.retain(|n| !replaced.contains(n));
            }
            for limit in [1, 3, 200] {
                let mut cursor: Option<String> = None;
                let mut seen = Vec::new();
                loop {
                    let l = store
                        .listing(&reference, &filter, limit, cursor.as_deref())
                        .await
                        .unwrap();
                    assert_eq!(l.total, expected.len() as u64, "total of commit {i}");
                    let ids: BTreeSet<ObjectId> = l.page.items.iter().map(|n| n.id).collect();
                    let paths: Vec<(String, ObjectId)> = current
                        .iter()
                        .filter(|(_, n)| ids.contains(n))
                        .map(|(p, n)| (p.clone(), *n))
                        .collect();
                    assert_eq!(l.paths, paths, "paths of commit {i}");
                    seen.extend(l.page.items.iter().map(|n| n.id));
                    cursor = l.page.next_cursor;
                    if cursor.is_none() {
                        break;
                    }
                }
                assert_eq!(seen.len(), expected.len(), "nothing listed twice");
                assert_eq!(seen.into_iter().collect::<BTreeSet<_>>(), expected);
            }
        }
    }

    // Differences between random pairs.
    for _ in 0..40 {
        let (a, b) = (order[rng.below(order.len())], order[rng.below(order.len())]);
        let diff = store.diff(&a.to_hex(), &b.to_hex()).await.unwrap();
        let (va, vb) = (model.visible(a), model.visible(b));
        assert_eq!(
            diff.only_in_a.iter().copied().collect::<BTreeSet<_>>(),
            va.difference(&vb).copied().collect()
        );
        assert_eq!(
            diff.only_in_b.iter().copied().collect::<BTreeSet<_>>(),
            vb.difference(&va).copied().collect()
        );
        let (pa, pb) = (model.paths(a), model.paths(b));
        let mut expected = Vec::new();
        for path in path_names {
            let (x, y) = (
                pa.get(path).copied().flatten(),
                pb.get(path).copied().flatten(),
            );
            if x != y {
                expected.push((path.to_owned(), x, y));
            }
        }
        expected.sort();
        let mut got = diff.path_changes.clone();
        got.sort();
        assert_eq!(got, expected, "path changes between two commits");
    }
    db.drop().await;
}

#[tokio::test]
async fn names_ids_and_prefixes_resolve() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let root = store.get_ref("main").await.unwrap().commit_id;
    let hex = root.to_hex();
    assert_eq!(store.resolve_commit("main").await.unwrap(), root);
    assert_eq!(store.resolve_commit(&hex).await.unwrap(), root);
    assert_eq!(store.resolve_commit(&hex[..8]).await.unwrap(), root);
    assert_eq!(
        store
            .resolve_commit(&hex[..13].to_uppercase())
            .await
            .unwrap(),
        root
    );

    let e = store.resolve_commit("no/such/branch").await.unwrap_err();
    assert_eq!(e.code, ErrorCode::RefNotFound);
    let e = store.resolve_commit("0123456789abcdef").await.unwrap_err();
    assert_eq!(e.code, ErrorCode::CommitNotFound);
    assert_eq!(e.hint, "Check the id with jennydb_log.");
    // Seven digits are too few to be an id, so this is read as a ref name.
    assert_eq!(
        store.resolve_commit(&hex[..7]).await.unwrap_err().code,
        ErrorCode::RefNotFound
    );

    // Two commits and two nodes that share their first ten digits.
    let (c1, c2) = (
        format!("{}{}", &hex[..10], "1".repeat(54)),
        format!("{}{}", &hex[..10], "2".repeat(54)),
    );
    for c in [&c1, &c2] {
        db.admin_sql(&format!(
            "BEGIN; INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ('\\x{c}', 4, 0, 1, '\\x00');
             INSERT INTO jennydb.commits (id, author, generation, created_at) VALUES ('\\x{c}', 'x', 1, now()); COMMIT;"
        ))
        .await;
    }
    let e = store.resolve_commit(&hex[..10]).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::AmbiguousId);
    assert!(
        e.hint.starts_with("Use a longer id. Candidates: "),
        "{}",
        e.hint
    );
    for candidate in [&hex, &c1, &c2] {
        assert!(e.hint.contains(candidate.as_str()), "{}", e.hint);
    }
    assert_eq!(
        store.resolve_commit(&hex[..11]).await.unwrap(),
        root,
        "one more digit is enough"
    );

    // The SQL function: NULL for unknown, an error (not a wrong answer) for ambiguous,
    // and no wildcards.
    let resolve = |arg: String| {
        let db = &db;
        async move {
            db.query(&format!("SELECT encode(jennydb.resolve('{arg}'), 'hex')"))
                .await[0]
                .get::<_, Option<String>>(0)
        }
    };
    assert_eq!(resolve("main".into()).await, Some(hex.clone()));
    assert_eq!(resolve(hex[..11].to_owned()).await, Some(hex.clone()));
    for unknown in ["nope", "%", "a90f_768", "a90fb76%", &hex[..7]] {
        assert_eq!(resolve(unknown.to_owned()).await, None, "{unknown}");
    }
    let e = db
        .execute_as_admin_expect_err(&format!("SELECT jennydb.resolve('{}')", &hex[..10]))
        .await;
    assert!(
        e.as_db_error().unwrap().message().contains("ambiguous"),
        "{e:?}"
    );

    // Nodes resolve the same way.
    let node = text_node("note", "hello", None, &[]);
    store
        .write_nodes(std::slice::from_ref(&node))
        .await
        .unwrap();
    assert_eq!(
        store.resolve_node(&node.id.to_hex()[..8]).await.unwrap(),
        node.id
    );
    assert_eq!(
        store.resolve_node("ffffffffffff").await.unwrap_err().code,
        ErrorCode::NodeNotFound
    );
    assert_eq!(
        store.resolve_node("xyz").await.unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    db.drop().await;
}

#[tokio::test]
async fn listing_filters_pages_and_previews() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("work", "main", None).await.unwrap();
    let mut prepared = Vec::new();
    for i in 0..7 {
        let attrs = format!(r#"{{"n": {i}, "verified": {}}}"#, i % 2 == 0);
        prepared.push(text_node(
            if i < 5 { "lemma" } else { "note" },
            &format!("content of fact {i}"),
            Some(&attrs),
            &[],
        ));
    }
    // Content that is not text, content larger than one chunk, and split JSON.
    let binary = prepare_node(&NodeInput {
        content: Some(&[0u8, 159, 146, 150, 0, 1]),
        ..NodeInput::new("blob")
    })
    .unwrap();
    let big_text = "0123456789".repeat(20_000);
    let big = text_node("trace", &big_text, None, &[]);
    let json = format!(r#"{{"tool": "search", "output": "{}"}}"#, "x".repeat(3000));
    let split = prepare_node(&NodeInput {
        content: Some(json.as_bytes()),
        content_type: Some("application/json"),
        ..NodeInput::new("tool_call")
    })
    .unwrap();
    let empty = prepare_node(&NodeInput::new("marker")).unwrap();
    prepared.extend([binary.clone(), big.clone(), split.clone(), empty.clone()]);
    store.write_nodes(&prepared).await.unwrap();
    let all: Vec<ObjectId> = prepared.iter().map(|p| p.id).collect();
    store
        .commit(
            &who("a"),
            &CommitRequest {
                branch: "work",
                adds: &all,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Nothing is visible on main; everything on the branch.
    assert!(
        store
            .nodes("main", &NodeFilter::default(), 50, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let page = store
        .nodes("work", &NodeFilter::default(), 50, None)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 11);
    assert_eq!(page.next_cursor, None);

    // Filters.
    let lemmas = store
        .nodes(
            "work",
            &NodeFilter {
                kind: Some("lemma"),
                ..Default::default()
            },
            50,
            None,
        )
        .await
        .unwrap();
    assert_eq!(lemmas.items.len(), 5);
    let verified = NodeFilter {
        kind: Some("lemma"),
        where_attrs: Some(r#"{"verified": true}"#),
        ..Default::default()
    };
    let found = store.nodes("work", &verified, 50, None).await.unwrap();
    assert_eq!(found.items.len(), 3);
    assert!(
        found
            .items
            .iter()
            .all(|n| n.attrs.contains("\"verified\": true"))
    );
    for bad in ["[1]", "not json", "1"] {
        let e = store
            .nodes(
                "work",
                &NodeFilter {
                    where_attrs: Some(bad),
                    ..Default::default()
                },
                50,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument, "{bad}");
    }

    // Paging walks every row exactly once, in the same order as one big page.
    let mut walked = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = store
            .nodes("work", &NodeFilter::default(), 4, cursor.as_deref())
            .await
            .unwrap();
        assert!(page.items.len() <= 4);
        walked.extend(page.items.iter().map(|n| n.id));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(walked, page.items.iter().map(|n| n.id).collect::<Vec<_>>());
    let e = store
        .nodes("work", &NodeFilter::default(), 4, Some("garbage"))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidArgument);

    // Metadata and previews.
    let by_id: HashMap<ObjectId, _> = page.items.iter().map(|n| (n.id, n.clone())).collect();
    let first = &by_id[&prepared[0].id];
    assert_eq!(
        (first.kind.as_str(), first.content_type.as_str()),
        ("lemma", "text/plain")
    );
    assert_eq!(first.size, Some("content of fact 0".len() as u64));
    assert_eq!(first.preview.as_deref(), Some("content of fact 0"));
    assert_eq!(
        by_id[&binary.id].preview, None,
        "binary content has no preview"
    );
    assert_eq!(by_id[&binary.id].content_type, "application/octet-stream");
    assert_eq!(by_id[&empty.id].size, None);
    assert_eq!(by_id[&empty.id].preview, None);
    let big_info = &by_id[&big.id];
    assert_eq!(big_info.size, Some(200_000));
    assert_eq!(
        big_info.preview.as_deref(),
        Some(&big_text[..500]),
        "the first 500 characters only"
    );
    let split_info = &by_id[&split.id];
    assert_eq!(
        split_info.size,
        Some(json.replace(": ", ":").replace(", ", ",").len() as u64),
        "size of what a read returns"
    );
    assert!(
        split_info
            .preview
            .as_deref()
            .unwrap()
            .starts_with(r#"{"output":{"$jref":""#)
    );

    assert_eq!(store.node_info(&prepared[0].id).await.unwrap(), *first);
    assert_eq!(
        store
            .node_info(&ObjectId::from_bytes([5; 32]))
            .await
            .unwrap_err()
            .code,
        ErrorCode::NodeNotFound
    );
    assert_eq!(
        store
            .nodes("nope", &NodeFilter::default(), 5, None)
            .await
            .unwrap_err()
            .code,
        ErrorCode::RefNotFound
    );
    db.drop().await;
}

#[tokio::test]
async fn history_paths_provenance_and_stats() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("a", "main", None).await.unwrap();
    store.create_branch("b", "main", None).await.unwrap();

    // A small derivation chain: axiom <- lemma <- theorem, and a note on the side.
    let axiom = text_node("axiom", "0 is a number", None, &[]);
    let lemma = text_node("lemma", "n + 0 = n", None, &[axiom.id]);
    let theorem = text_node("theorem", "a + b = b + a", None, &[lemma.id, axiom.id]);
    let note = text_node("note", &"shared note ".repeat(100), None, &[]);
    store
        .write_nodes(&[axiom.clone(), lemma.clone(), theorem.clone(), note.clone()])
        .await
        .unwrap();

    let c1 = store
        .commit(
            &who("alice"),
            &CommitRequest {
                branch: "a",
                adds: &[axiom.id, lemma.id, note.id],
                paths: &[("plan/current".into(), Some(lemma.id))],
                message: Some("groundwork"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let c2 = store
        .commit(
            &who("alice"),
            &CommitRequest {
                branch: "a",
                adds: &[theorem.id],
                paths: &[
                    ("plan/current".into(), Some(theorem.id)),
                    ("plan/done".into(), Some(lemma.id)),
                ],
                message: Some("the theorem"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Bob independently records the same note on his branch.
    store
        .commit(
            &who("bob"),
            &CommitRequest {
                branch: "b",
                adds: &[note.id],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // log: newest first, limited.
    let log = store.log("a", 10).await.unwrap();
    assert_eq!(
        log.iter().map(|c| c.id).collect::<Vec<_>>(),
        vec![c2.id, c1.id, c1.parents[0]]
    );
    assert_eq!(log[0], c2, "the same CommitInfo the commit returned");
    assert_eq!(log[1].message.as_deref(), Some("groundwork"));
    assert_eq!(store.log("a", 1).await.unwrap().len(), 1);
    assert_eq!(store.log(&c1.id.to_hex()[..12], 10).await.unwrap().len(), 2);

    // Paths, now and in the past.
    assert_eq!(
        store.path("a", "plan/current").await.unwrap(),
        Some(theorem.id)
    );
    assert_eq!(
        store.path(&c1.id.to_hex(), "plan/current").await.unwrap(),
        Some(lemma.id)
    );
    assert_eq!(store.path("a", "plan/none").await.unwrap(), None);
    assert_eq!(store.path("main", "plan/current").await.unwrap(), None);
    assert_eq!(
        store.path("a", "/bad").await.unwrap_err().code,
        ErrorCode::InvalidPath
    );

    // diff between the two branches.
    let diff = store.diff("a", "b").await.unwrap();
    let mut only_a = diff.only_in_a.clone();
    only_a.sort();
    let mut expected = vec![axiom.id, lemma.id, theorem.id];
    expected.sort();
    assert_eq!(only_a, expected);
    assert!(diff.only_in_b.is_empty(), "the note is on both sides");
    let mut changes = diff.path_changes.clone();
    changes.sort();
    assert_eq!(
        changes,
        vec![
            ("plan/current".to_owned(), Some(theorem.id), None),
            ("plan/done".to_owned(), Some(lemma.id), None),
        ]
    );
    assert_eq!(store.diff("a", "a").await.unwrap(), Default::default());

    // Provenance: the theorem, what it was derived from, and what those were derived from.
    let tree = store.derivation(&theorem.id, 5).await.unwrap();
    let levels: Vec<(ObjectId, u32)> = tree.iter().map(|(n, d)| (n.id, *d)).collect();
    assert_eq!(levels[0], (theorem.id, 0));
    assert!(
        levels.contains(&(lemma.id, 1)) && levels.contains(&(axiom.id, 1)),
        "the axiom at its smallest depth"
    );
    assert_eq!(levels.len(), 3);
    assert_eq!(tree[0].0.derived_from.len(), 2);
    assert_eq!(store.derivation(&theorem.id, 0).await.unwrap().len(), 1);
    assert_eq!(
        store
            .derivation(&ObjectId::from_bytes([3; 32]), 5)
            .await
            .unwrap_err()
            .code,
        ErrorCode::NodeNotFound
    );

    // Stats: the note was produced twice and stored once.
    let stats = store.stats().await.unwrap();
    let produced = "0 is a number".len() + "n + 0 = n".len() + "a + b = b + a".len() + 2 * 1200;
    assert_eq!(stats.produced_bytes, produced as u64);
    assert!(stats.stored_bytes > 0);
    assert_eq!((stats.nodes, stats.commits, stats.refs), (4, 4, 3));
    let stored: i64 = db
        .query("SELECT sum(octet_length(data))::bigint FROM jennydb.objects")
        .await[0]
        .get(0);
    assert_eq!(stats.stored_bytes, stored as u64);
    let ratio = stats.dedup_ratio.unwrap();
    assert!(
        (ratio - produced as f64 / stored as f64).abs() < 0.01,
        "{ratio}"
    );
    db.drop().await;
}

#[tokio::test]
async fn readers_and_agents_can_query() {
    let Some((mut db, admin)) = setup().await else {
        return;
    };
    let reader = db
        .create_login_role("jdb_reader", "IN ROLE jennydb_reader")
        .await;
    let agent = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let node = text_node("note", "visible to all", None, &[]);
    admin
        .write_nodes(std::slice::from_ref(&node))
        .await
        .unwrap();
    admin.create_branch("pub", "main", None).await.unwrap();
    admin
        .commit(
            &who("x"),
            &CommitRequest {
                branch: "pub",
                adds: &[node.id],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for role in [&reader, &agent] {
        let store = db.store_as(role).await;
        assert_eq!(
            store
                .nodes("pub", &NodeFilter::default(), 10, None)
                .await
                .unwrap()
                .items
                .len(),
            1
        );
        assert_eq!(store.log("pub", 5).await.unwrap().len(), 2);
        assert!(
            store
                .diff("pub", "main")
                .await
                .unwrap()
                .only_in_a
                .contains(&node.id)
        );
        assert_eq!(store.stats().await.unwrap().nodes, 1);
        assert_eq!(store.derivation(&node.id, 3).await.unwrap().len(), 1);
        assert_eq!(
            store
                .read_node_content(&node.id, 1 << 20)
                .await
                .unwrap()
                .unwrap(),
            b"visible to all"
        );
    }
    db.drop().await;
}

/// Issue log #17, #18, #19, #33, #34: listings at the scale of real use. A status
/// written again under the same path must not come back next to the one it replaced,
/// a prefix of paths must be a filter, and a listing must say how many there are.
#[tokio::test]
async fn current_versions_path_prefixes_and_counts() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("work", "main", None).await.unwrap();
    let put = |node: PreparedNode, path: Option<&'static str>| {
        let store = store.clone();
        async move {
            store
                .write_nodes(std::slice::from_ref(&node))
                .await
                .unwrap();
            let paths: Vec<(String, Option<ObjectId>)> = path
                .map(|p| (p.to_owned(), Some(node.id)))
                .into_iter()
                .collect();
            store
                .commit(
                    &who("a"),
                    &CommitRequest {
                        branch: "work",
                        adds: &[node.id],
                        paths: &paths,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            node.id
        }
    };
    let status = r#"{"paper": "C5"}"#;
    let old = put(
        text_node("paper_status", "C5: round 1", Some(status), &[]),
        Some("chunni/C5/status"),
    )
    .await;
    let new = put(
        text_node("paper_status", "C5: round 2", Some(status), &[]),
        Some("chunni/C5/status"),
    )
    .await;
    let mut reviews = Vec::new();
    for (i, path) in [
        "chunni/C5/review/1",
        "chunni/C5/review/2",
        "chunni/C6/review/1",
    ]
    .into_iter()
    .enumerate()
    {
        reviews.push(
            put(
                text_node("review_point", &format!("point {i}"), None, &[]),
                Some(path),
            )
            .await,
        );
    }
    let note = put(text_node("note", "no path", None, &[]), None).await;

    let list = |filter: NodeFilter<'static>| {
        let store = store.clone();
        async move {
            let page = store.nodes("work", &filter, 100, None).await.unwrap();
            let total = store.count_nodes("work", &filter).await.unwrap();
            assert_eq!(total as usize, page.items.len());
            page.items
                .into_iter()
                .map(|n| n.id)
                .collect::<BTreeSet<_>>()
        }
    };
    // Every version, as before.
    let all = list(NodeFilter {
        kind: Some("paper_status"),
        ..Default::default()
    })
    .await;
    assert_eq!(all, BTreeSet::from([old, new]));
    // Only the current one; facts never named by a path stay.
    let current = list(NodeFilter {
        exclude_replaced: true,
        ..Default::default()
    })
    .await;
    let mut expected: BTreeSet<ObjectId> = reviews.iter().copied().collect();
    expected.extend([new, note]);
    assert_eq!(current, expected);
    // By prefix of path.
    let c5 = list(NodeFilter {
        path_prefix: Some("chunni/C5/review/"),
        ..Default::default()
    })
    .await;
    assert_eq!(c5, BTreeSet::from([reviews[0], reviews[1]]));
    let none = list(NodeFilter {
        path_prefix: Some("chunni/C9/"),
        ..Default::default()
    })
    .await;
    assert!(none.is_empty());
    // A replaced version is pointed at by no path now, so a prefix never finds it.
    let status_only = list(NodeFilter {
        path_prefix: Some("chunni/C5/status"),
        ..Default::default()
    })
    .await;
    assert_eq!(status_only, BTreeSet::from([new]));

    // The paths of listed nodes.
    let paths = store
        .paths_of("work", &[old, new, reviews[2], note])
        .await
        .unwrap();
    assert_eq!(
        paths,
        [
            ("chunni/C5/status".to_owned(), new),
            ("chunni/C6/review/1".to_owned(), reviews[2])
        ]
    );
    assert!(store.paths_of("work", &[]).await.unwrap().is_empty());

    // Near misses: the same place under another name, or another case.
    let near = store
        .similar_paths("work", "chunni/P5/status", 3)
        .await
        .unwrap();
    assert_eq!(near[0], "chunni/C5/status", "{near:?}");
    let near = store
        .similar_paths("work", "Chunni/C5/Status", 3)
        .await
        .unwrap();
    assert_eq!(near[0], "chunni/C5/status", "{near:?}");
    assert!(
        store
            .similar_paths("work", "zzz", 3)
            .await
            .unwrap()
            .is_empty()
    );

    let bad = store
        .nodes(
            "work",
            &NodeFilter {
                path_prefix: Some("a\nb"),
                ..Default::default()
            },
            10,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(bad.code, ErrorCode::InvalidArgument);
    db.drop().await;
}

/// SPEC A.15: what depends on a fact, links included, and which of it a ref shows.
#[tokio::test]
async fn impact_follows_derivations_and_links() {
    let Some((db, store)) = setup().await else {
        return;
    };
    store.create_branch("work", "main", None).await.unwrap();
    let a = text_node("fact", "a", None, &[]);
    let b = text_node("lemma", "b uses a", None, &[a.id]);
    let c = text_node("result", "c uses b", None, &[b.id]);
    let d = text_node("fact", "d", None, &[]);
    let link = jennydb_store::core::prepare_link(
        d.id,
        a.id,
        "contradicts",
        Some("d shows a fails for n = 0"),
    )
    .unwrap();
    let all = [a.clone(), b.clone(), c.clone(), d.clone(), link.clone()];
    store.write_nodes(&all).await.unwrap();
    let ids: Vec<ObjectId> = all.iter().map(|n| n.id).collect();
    store
        .commit(
            &who("a"),
            &CommitRequest {
                branch: "work",
                adds: &ids,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .commit(
            &who("a"),
            &CommitRequest {
                branch: "work",
                retracts: &[c.id],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let impact = store.impact("work", &a.id, 5, 100).await.unwrap();
    assert_eq!(impact.node.id, a.id);
    assert_eq!(impact.total, 3);
    let found: BTreeMap<ObjectId, (u32, bool, Option<jennydb_store::core::Link>)> = impact
        .items
        .iter()
        .map(|i| (i.info.id, (i.depth, i.on_ref, i.link.clone())))
        .collect();
    assert_eq!(found[&b.id], (1, true, None));
    // Retracted on work, but still derived from a: listed, not shown.
    assert_eq!(found[&c.id], (2, false, None));
    let (depth, on_ref, read) = found[&link.id].clone();
    assert_eq!((depth, on_ref), (1, true));
    let read = read.expect("a link");
    assert_eq!(
        (read.relation.as_str(), read.from, read.to),
        ("contradicts", d.id, a.id)
    );
    // Nearest first.
    assert!(impact.items.windows(2).all(|w| w[0].depth <= w[1].depth));

    // The other end of the link sees it too; main shows none of it.
    let from_d = store.impact("main", &d.id, 5, 100).await.unwrap();
    assert_eq!(from_d.items.len(), 1);
    assert!(!from_d.items[0].on_ref);
    // Limits.
    assert_eq!(store.impact("work", &a.id, 1, 100).await.unwrap().total, 2);
    let one = store.impact("work", &a.id, 5, 1).await.unwrap();
    assert_eq!((one.items.len(), one.total), (1, 3));
    // A fact nothing depends on.
    assert_eq!(store.impact("work", &c.id, 5, 100).await.unwrap().total, 0);
    assert_eq!(
        store
            .impact("work", &ObjectId::from_bytes([7; 32]), 5, 100)
            .await
            .unwrap_err()
            .code,
        ErrorCode::NodeNotFound
    );

    // A database from before migration 4 keeps working; impact says what to do.
    db.admin_sql(
        "DROP FUNCTION jennydb.dependents(bytea, integer); \
         DROP FUNCTION jennydb.visible_at(text, bytea[]); \
         DELETE FROM jennydb.schema_migrations WHERE version = 4",
    )
    .await;
    store.ensure_ready().await.unwrap();
    assert_eq!(store.schema_status().await.unwrap().pending(), vec![4]);
    let e = store.impact("work", &a.id, 5, 100).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::SchemaMismatch);
    assert!(e.hint.contains("jennydb init"), "{}", e.hint);
    assert!(
        store
            .nodes("work", &NodeFilter::default(), 10, None)
            .await
            .is_ok()
    );
    assert_eq!(
        store.init(InitOptions::default()).await.unwrap().applied,
        vec![4]
    );
    assert_eq!(store.impact("work", &a.id, 5, 100).await.unwrap().total, 3);
}
