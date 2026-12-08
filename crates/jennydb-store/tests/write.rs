//! T6: the write path and verified reads, on a real Postgres.

use jennydb_store::core::{ErrorCode, NodeInput, ObjectId, PreparedNode, prepare_node};
use jennydb_store::testing::TestDb;
use jennydb_store::{InitOptions, Store};

const LIMIT: u64 = 1 << 30;

async fn setup() -> Option<(TestDb, Store)> {
    let db = TestDb::create().await?;
    let store = db.store().await;
    store.init(InitOptions::default()).await.unwrap();
    Some((db, store))
}

fn noise(seed: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    blake3_xof(seed, &mut out);
    out
}

/// Deterministic pseudo-random bytes without extra dependencies: a tiny xorshift.
fn blake3_xof(seed: &str, out: &mut [u8]) {
    let mut state = seed.bytes().fold(0x9e37_79b9_7f4a_7c15u64, |s, b| {
        (s ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    for byte in out {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state as u8;
    }
}

fn node(kind: &str, content: &[u8], content_type: Option<&str>) -> PreparedNode {
    prepare_node(&NodeInput {
        content: Some(content),
        content_type,
        ..NodeInput::new(kind)
    })
    .unwrap()
}

async fn count(db: &TestDb, table: &str) -> i64 {
    db.query(&format!("SELECT count(*) FROM jennydb.{table}"))
        .await[0]
        .get(0)
}

#[tokio::test]
async fn write_then_read_back_verified() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let source_a = ObjectId::from_bytes([0xa1; 32]);
    let source_b = ObjectId::from_bytes([0xb2; 32]);
    let key = ObjectId::from_bytes([0xc3; 32]);
    let prepared = prepare_node(&NodeInput {
        content: Some("theorem add_comm : a + b = b + a".as_bytes()),
        content_type: Some("text/x-lean"),
        attrs: Some(r#"{"verified": true, "statement": "add_comm", "score": 0.7}"#),
        derived_from: &[source_b, source_a],
        canonical_key: Some(key),
        ..NodeInput::new("lemma")
    })
    .unwrap();

    let report = store
        .write_nodes(std::slice::from_ref(&prepared))
        .await
        .unwrap();
    assert_eq!(
        (
            report.new_objects,
            report.existing_objects,
            report.new_nodes
        ),
        (2, 0, 1)
    );
    assert!(report.new_raw_bytes > 0 && report.new_stored_bytes > 0);

    // The same write again stores nothing.
    let again = store
        .write_nodes(std::slice::from_ref(&prepared))
        .await
        .unwrap();
    assert_eq!(
        (again.new_objects, again.existing_objects, again.new_nodes),
        (0, 2, 0)
    );

    // Reads verify hashes and give back exactly what was written.
    assert_eq!(store.read_node(&prepared.id).await.unwrap(), prepared.node);
    let content = store
        .read_node_content(&prepared.id, LIMIT)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(content, b"theorem add_comm : a + b = b + a");

    // The query rows.
    let rows = db
        .query(
            "SELECT kind, content_type, payload_tag, payload_size, attrs::text, encode(canonical_key, 'hex'), \
                    db_user = current_user, \
                    (SELECT string_agg(encode(parent, 'hex'), ',' ORDER BY ord) FROM jennydb.node_parents p WHERE p.child = n.id) \
             FROM jennydb.nodes n",
        )
        .await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.get::<_, String>(0), "lemma");
    assert_eq!(row.get::<_, String>(1), "text/x-lean");
    assert_eq!(row.get::<_, i16>(2), 1);
    assert_eq!(row.get::<_, i64>(3), 32);
    let attrs: serde_json::Value = serde_json::from_str(&row.get::<_, String>(4)).unwrap();
    assert_eq!(
        attrs,
        serde_json::json!({"verified": true, "statement": "add_comm", "score": 0.7})
    );
    assert_eq!(row.get::<_, String>(5), "c3".repeat(32));
    assert!(row.get::<_, bool>(6));
    // Sorted by default: a1.. before b2..
    assert_eq!(
        row.get::<_, String>(7),
        format!("{},{}", "a1".repeat(32), "b2".repeat(32))
    );
    // Node -> payload is the one object reference.
    assert_eq!(count(&db, "object_refs").await, 1);
    db.drop().await;
}

#[tokio::test]
async fn a_node_without_content_or_attrs() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let prepared = prepare_node(&NodeInput::new("marker")).unwrap();
    store
        .write_nodes(std::slice::from_ref(&prepared))
        .await
        .unwrap();
    assert_eq!(
        store.read_node_content(&prepared.id, LIMIT).await.unwrap(),
        None
    );
    let row = &db.query("SELECT content_type, payload_tag IS NULL, payload_size IS NULL, attrs::text FROM jennydb.nodes").await[0];
    assert_eq!(row.get::<_, String>(0), "application/octet-stream");
    assert!(row.get::<_, bool>(1) && row.get::<_, bool>(2));
    assert_eq!(row.get::<_, String>(3), "{}");
    db.drop().await;
}

#[tokio::test]
async fn a_hundred_concurrent_writers_store_the_same_content_once() {
    // T6 acceptance: 100 concurrent writers write the same content; objects has one row
    // per object, and what is read back verifies.
    let Some((db, store)) = setup().await else {
        return;
    };
    let big = noise("shared", 300_000); // a Blob with several chunks
    let shared = node("trace", &big, None);
    let expected_objects = shared.objects.len() as i64;

    let mut tasks = Vec::new();
    for i in 0..100 {
        let store = store.clone();
        let shared = shared.clone();
        tasks.push(tokio::spawn(async move {
            // Each writer also writes one thing of its own.
            let own = node("note", format!("writer {i}").as_bytes(), Some("text/plain"));
            let report = store.write_nodes(&[shared, own]).await.unwrap();
            report.new_objects
        }));
    }
    let mut total_new = 0;
    for task in tasks {
        total_new += task.await.unwrap();
    }
    // Shared objects once, plus 2 objects (chunk + node) per writer.
    assert_eq!(total_new as i64, expected_objects + 200);
    // In the table: those, plus the root commit that init wrote.
    assert_eq!(count(&db, "objects").await, expected_objects + 200 + 1);
    assert_eq!(count(&db, "nodes").await, 101);
    let duplicates: i64 = db
        .query("SELECT count(*) FROM (SELECT id FROM jennydb.objects GROUP BY id HAVING count(*) > 1) d")
        .await[0]
        .get(0);
    assert_eq!(duplicates, 0);
    assert_eq!(
        store
            .read_node_content(&shared.id, LIMIT)
            .await
            .unwrap()
            .unwrap(),
        big
    );
    db.drop().await;
}

#[tokio::test]
async fn json_is_split_stored_once_and_restored() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let context = "system prompt ".repeat(500); // 7000 bytes, repeated across steps
    let step = |n: u32| {
        format!(
            r#"{{ "step": {n}, "context": "{context}", "big": "{}" }}"#,
            "Z".repeat(100_000)
        )
    };
    let nodes: Vec<PreparedNode> = (0..5)
        .map(|n| {
            node(
                "step",
                step(n).as_bytes(),
                Some("application/json; charset=utf-8"),
            )
        })
        .collect();
    let report = store.write_nodes(&nodes).await.unwrap();
    assert_eq!(report.new_nodes, 5);

    // The two long strings are shared by all five steps: stored once.
    let raw_total: i64 = (0..5).map(|n| step(n).len() as i64).sum();
    assert!(
        report.new_stored_bytes < 2000,
        "stored {} bytes for {raw_total} written",
        report.new_stored_bytes
    );

    for (n, prepared) in nodes.iter().enumerate() {
        let restored = store
            .read_node_content(&prepared.id, LIMIT)
            .await
            .unwrap()
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&restored).unwrap();
        assert_eq!(value["step"], n as u64);
        assert_eq!(value["context"], context.as_str());
        assert_eq!(value["big"].as_str().unwrap().len(), 100_000);
    }
    // Node -> document, Node -> each long string, Blob -> its chunks.
    assert!(count(&db, "object_refs").await >= 15);
    db.drop().await;
}

#[tokio::test]
async fn reads_have_a_byte_budget() {
    let Some((db, store)) = setup().await else {
        return;
    };
    // A megabyte of zeros is one small blob; the budget is checked from the manifest.
    let zeros = node("zeros", &vec![0u8; 1 << 20], None);
    // The same 5000-byte string used 200 times is one small chunk plus a small document.
    let s = "r".repeat(5000);
    let repeated = format!("[{}]", vec![format!("\"{s}\""); 200].join(","));
    let amplified = node("amplified", repeated.as_bytes(), Some("application/json"));
    store
        .write_nodes(&[zeros.clone(), amplified.clone()])
        .await
        .unwrap();

    for (id, size) in [(zeros.id, 1u64 << 20), (amplified.id, 1_000_000)] {
        let e = store.read_node_content(&id, size / 2).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        assert!(
            e.hint.starts_with("Field max_bytes: the content is "),
            "{}",
            e.hint
        );
        assert!(
            store
                .read_node_content(&id, 2 * size)
                .await
                .unwrap()
                .is_some()
        );
    }
    db.drop().await;
}

#[tokio::test]
async fn many_objects_cross_batch_boundaries() {
    let Some((db, store)) = setup().await else {
        return;
    };
    // 6000 nodes: more rows than one batch; and 20 MiB of content: more bytes than one.
    let small: Vec<PreparedNode> = (0..6000)
        .map(|i| {
            node(
                "item",
                format!("item number {i}").as_bytes(),
                Some("text/plain"),
            )
        })
        .collect();
    let report = store.write_nodes(&small).await.unwrap();
    assert_eq!((report.new_objects, report.new_nodes), (12_000, 6000));
    assert_eq!(count(&db, "nodes").await, 6000);

    let large: Vec<PreparedNode> = (0..5)
        .map(|i| node("blob", &noise(&format!("large{i}"), 4 << 20), None))
        .collect();
    store.write_nodes(&large).await.unwrap();
    for prepared in &large {
        let back = store
            .read_node_content(&prepared.id, LIMIT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(back.len(), 4 << 20);
    }
    assert_eq!(
        store
            .read_node_content(&small[5999].id, LIMIT)
            .await
            .unwrap()
            .unwrap(),
        b"item number 5999"
    );
    db.drop().await;
}

#[tokio::test]
async fn missing_and_corrupt_objects_are_reported() {
    let Some((db, store)) = setup().await else {
        return;
    };
    let e = store
        .read_node(&ObjectId::from_bytes([7; 32]))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NodeNotFound);
    assert_eq!(e.hint, "Check the id with jennydb_query.");

    let prepared = node("note", b"the real content", Some("text/plain"));
    store
        .write_nodes(std::slice::from_ref(&prepared))
        .await
        .unwrap();
    let chunk = prepared.objects[0].id;
    // A chunk id is not a node.
    assert_eq!(
        store.read_node(&chunk).await.unwrap_err().code,
        ErrorCode::NodeNotFound
    );

    // Damage the chunk: same size, different bytes. Reads must notice.
    db.admin_sql(&format!(
        "UPDATE jennydb.objects SET data = 'THE REAL CONTENT' WHERE id = '\\x{chunk}'"
    ))
    .await;
    let e = store
        .read_node_content(&prepared.id, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptObject);
    assert!(e.hint.contains(&chunk.to_hex()));

    // Remove it: also corrupt, naming the missing object.
    db.admin_sql(&format!(
        "DELETE FROM jennydb.object_refs WHERE dst = '\\x{chunk}'"
    ))
    .await;
    db.admin_sql(&format!(
        "DELETE FROM jennydb.objects WHERE id = '\\x{chunk}'"
    ))
    .await;
    let e = store
        .read_node_content(&prepared.id, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptObject);
    db.drop().await;
}

#[tokio::test]
async fn squatted_ids_are_detected_by_honest_writers() {
    let Some((mut db, _)) = setup().await else {
        return;
    };
    let alice = db
        .create_login_role("jdb_alice", "IN ROLE jennydb_agent")
        .await;
    let mallory = db
        .create_login_role("jdb_mallory", "IN ROLE jennydb_agent")
        .await;
    let as_alice = db.store_as(&alice).await;

    // 1. Mallory stores garbage of another size under the id of a chunk alice will write.
    let a = node("lemma", b"alice's proof", Some("text/plain"));
    let chunk = a.objects[0].id;
    db.execute_as(&mallory, &format!(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ('\\x{chunk}', 1, 0, 3, 'bad')"
    ))
    .await
    .unwrap();
    let e = as_alice
        .write_nodes(std::slice::from_ref(&a))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptObject);
    assert!(
        e.message.contains(&mallory),
        "names who wrote the bad row: {}",
        e.message
    );
    assert_eq!(
        count(&db, "nodes").await,
        0,
        "nothing of alice's write was kept"
    );

    // 2. Mallory writes the real object of a node, but lying query rows (verified: true).
    let b = prepare_node(&NodeInput {
        attrs: Some(r#"{"verified": false}"#),
        ..NodeInput::new("claim")
    })
    .unwrap();
    let body = &b.objects[0].body;
    let hex: String = body.iter().map(|x| format!("{x:02x}")).collect();
    db.execute_as(&mallory, &format!(
        "INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ('\\x{}', 3, 0, {}, '\\x{hex}')",
        b.id, body.len()
    ))
    .await
    .unwrap();
    db.execute_as(&mallory, &format!(
        "INSERT INTO jennydb.nodes (id, kind, attrs) VALUES ('\\x{}', 'claim', '{{\"verified\": true}}')",
        b.id
    ))
    .await
    .unwrap();
    let e = as_alice
        .write_nodes(std::slice::from_ref(&b))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptObject);
    assert!(
        e.message.contains("query rows do not match"),
        "{}",
        e.message
    );
    assert!(e.message.contains(&mallory), "{}", e.message);

    // 3. An honest duplicate by another agent is fine, and both see the same node.
    let c = node("note", b"shared honest content", Some("text/plain"));
    as_alice
        .write_nodes(std::slice::from_ref(&c))
        .await
        .unwrap();
    let as_mallory = db.store_as(&mallory).await;
    let report = as_mallory
        .write_nodes(std::slice::from_ref(&c))
        .await
        .unwrap();
    assert_eq!((report.new_objects, report.new_nodes), (0, 0));
    let who: String = db
        .query(&format!(
            "SELECT db_user FROM jennydb.nodes WHERE id = '\\x{}'",
            c.id
        ))
        .await[0]
        .get(0);
    assert_eq!(who, alice, "the first writer is recorded");
    db.drop().await;
}

#[tokio::test]
async fn readers_cannot_write() {
    let Some((mut db, _)) = setup().await else {
        return;
    };
    let reader = db
        .create_login_role("jdb_reader", "IN ROLE jennydb_reader")
        .await;
    let e = db
        .store_as(&reader)
        .await
        .write_nodes(&[node("n", b"x", None)])
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    db.drop().await;
}
