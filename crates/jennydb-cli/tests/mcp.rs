//! T15: the MCP server, driven by a real MCP client over standard input and output
//! against a real Postgres. The tool list and the result envelopes are locked with
//! snapshots (ids, times, dates and role names are masked).

use std::process::{Command, Stdio};

use jennydb_store::testing::TestDb;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use serde_json::{Value, json};

type Client = RunningService<RoleClient, ClientConfig>;

/// Starts `jennydb mcp` the way an MCP client does, with only the given environment.
async fn start(url: Option<&str>, agent: Option<&str>, client_name: &str) -> Client {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    if let Some(url) = url {
        command.env("JENNYDB_URL", url);
    }
    if let Some(agent) = agent {
        command.env("JENNYDB_AGENT", agent);
    }
    command.env("JENNYDB_MODEL", "test-model").arg("mcp");
    let transport = TokioChildProcess::new(command).expect("start jennydb mcp");
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new(client_name, "1.0.0"),
    )
    .serve(transport)
    .await
    .expect("MCP handshake")
}

/// Calls a tool. Returns whether the result is marked as an error, and the envelope.
/// Every result must carry the same envelope as structured content and as JSON text,
/// and must never be a protocol error.
async fn call(client: &Client, tool: &str, arguments: Value) -> (bool, Value) {
    let arguments = arguments.as_object().expect("arguments object").clone();
    let result = client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments))
        .await
        .unwrap_or_else(|e| panic!("{tool}: protocol error: {e}"));
    let structured = result
        .structured_content
        .clone()
        .unwrap_or_else(|| panic!("{tool}: no structured content"));
    let wire = serde_json::to_value(&result).unwrap();
    let text = wire["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{tool}: no text content: {wire}"));
    let from_text: Value = serde_json::from_str(text).expect("the text is JSON");
    assert_eq!(from_text, structured, "{tool}: text and structured content");
    let is_error = result.is_error.unwrap_or(false);
    assert_eq!(structured["ok"], json!(!is_error), "{tool}: {structured}");
    (is_error, structured)
}

/// Calls a tool that must succeed and returns its `data`.
async fn ok(client: &Client, tool: &str, arguments: Value) -> Value {
    let (is_error, envelope) = call(client, tool, arguments).await;
    assert!(!is_error, "{tool}: {envelope}");
    envelope["data"].clone()
}

/// Calls a tool that must fail; returns the error code and the hint.
async fn fails(client: &Client, tool: &str, arguments: Value) -> (String, String) {
    let (is_error, envelope) = call(client, tool, arguments).await;
    assert!(is_error, "{tool} should have failed: {envelope}");
    let error = &envelope["error"];
    let hint = error["hint"].as_str().unwrap_or("").to_owned();
    assert!(!hint.is_empty(), "every error has a hint: {envelope}");
    assert!(!error["message"].as_str().unwrap_or("").is_empty());
    (error["code"].as_str().unwrap().to_owned(), hint)
}

/// Runs `jennydb --json <args>`; the command must succeed. Returns its `data`.
fn cli(url: &str, args: &[&str]) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    let output = command
        .env("JENNYDB_URL", url)
        .env("JENNYDB_AGENT", "admin")
        .arg("--json")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run jennydb");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let value: Value =
        serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("{args:?}: {e}: {text}"));
    assert_eq!(value["ok"], true, "{args:?}: {value}");
    value["data"].clone()
}

macro_rules! snapshot {
    ($name:expr, $value:expr) => {
        // Evaluated here, outside the closure insta runs: the value may await.
        let value = &$value;
        insta::with_settings!({
            filters => vec![
                (r"[0-9a-f]{64}", "[id]"),
                (r#""short_id": "[0-9a-f]{12}""#, r#""short_id": "[short]""#),
                (r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z", "[time]"),
                (r#""(owner|db_user)": "[^"]*""#, r#""$1": "[role]""#),
                (r#""session": "mcp-[0-9a-f]{12}""#, r#""session": "[session]""#),
                (r#""next_cursor": "\d+:\[id\]""#, r#""next_cursor": "[cursor]""#),
                (r"agents/a17/\d{8}", "agents/a17/[date]"),
            ],
            prepend_module_to_snapshot => false,
        }, {
            insta::assert_json_snapshot!($name, value);
        });
    };
}

fn id_of(value: &Value) -> String {
    value.as_str().expect("an id").to_owned()
}

fn len(value: &Value) -> usize {
    value.as_array().expect("a list").len()
}

const INSTRUCTIONS: &str = "\
JennyDB stores your work as versioned, deduplicated facts in Postgres, shared with other agents.
Workflow:
1. Call jennydb_query on \"main\" first to see what is already known. Do not redo existing work.
2. Before starting a shared subtask, call jennydb_claim so no one else does it at the same time.
3. Call jennydb_branch once to get your own branch. Never write to main directly.
4. Save results with jennydb_put. Put the ids of the facts you used in derived_from.
5. When a piece of work is done, call jennydb_merge to submit your branch into main.
All writes are safe to retry. On any error, follow error.hint.";

/// What a model is shown before it has done anything: the instructions and the twelve
/// tools with their schemas. Needs no database.
#[tokio::test]
async fn the_tool_list_is_locked() {
    let client = start(None, Some("a17"), "Test Client").await;

    let server = client.peer_info().expect("server info");
    assert_eq!(
        server.server_info.as_ref().map(|i| i.name.as_str()),
        Some("jennydb")
    );
    assert_eq!(server.instructions.as_deref(), Some(INSTRUCTIONS));

    let tools = client.list_all_tools().await.expect("tools/list");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(
        names,
        [
            "jennydb_status",
            "jennydb_branch",
            "jennydb_put",
            "jennydb_retract",
            "jennydb_query",
            "jennydb_read",
            "jennydb_log",
            "jennydb_diff",
            "jennydb_why",
            "jennydb_merge",
            "jennydb_merge_status",
            "jennydb_claim",
        ]
    );
    snapshot!("mcp_tools", serde_json::to_value(&tools).unwrap());

    // Mistakes come back as envelopes with a hint, not as protocol errors, and are
    // noticed before the database is needed.
    let (code, hint) = fails(&client, "jennydb_gc", json!({})).await;
    assert_eq!(code, "INVALID_ARGUMENT");
    assert!(hint.contains("jennydb_gc"), "{hint}");
    for (tool, arguments, mentions) in [
        ("jennydb_put", json!({}), "nodes"),
        (
            "jennydb_put",
            json!({ "nodes": [{ "content": "x" }] }),
            "kind",
        ),
        (
            "jennydb_put",
            json!({ "nodes": [{ "kind": "x", "contnt": "x" }] }),
            "contnt",
        ),
        ("jennydb_put", json!({ "nodes": [] }), "nodes"),
        ("jennydb_query", json!({ "limit": "many" }), "limit"),
        ("jennydb_why", json!({}), "node_id"),
        (
            "jennydb_merge_status",
            json!({ "request_id": "x" }),
            "request_id",
        ),
        ("jennydb_status", json!({ "verbose": true }), "verbose"),
    ] {
        let (code, hint) = fails(&client, tool, arguments.clone()).await;
        assert_eq!(code, "INVALID_ARGUMENT", "{tool} {arguments}");
        assert!(hint.contains(mentions), "{tool} {arguments}: {hint}");
    }
    let many: Vec<Value> = (0..101)
        .map(|i| json!({ "kind": "note", "content": format!("fact {i}") }))
        .collect();
    let (code, hint) = fails(&client, "jennydb_put", json!({ "nodes": many })).await;
    assert_eq!(code, "PAYLOAD_TOO_LARGE");
    assert_eq!(hint, "Split into batches of at most 100 facts and 16 MiB.");

    // No connection string: said plainly, with what to check.
    let (is_error, envelope) = call(&client, "jennydb_status", json!({})).await;
    assert!(is_error);
    snapshot!("mcp_error_envelope", envelope);

    client.cancel().await.expect("stop the server");
}

/// SPEC 13.2 by hand: look at what main knows about lemma-42, claim the task, save
/// three results that cite their sources, submit the merge. Along the way, every tool.
#[tokio::test]
async fn an_agent_works_through_a_task() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let admin_url = db.conn_string(None);
    let admin = admin_url.as_str();

    // Before `jennydb init`: the model is told what to ask for, and the same server
    // carries on once that has been done.
    let early = start(Some(admin), Some("early"), "Test Client").await;
    let (code, hint) = fails(&early, "jennydb_query", json!({})).await;
    assert_eq!(code, "NOT_INITIALIZED");
    assert!(hint.contains("jennydb init"), "{hint}");
    cli(admin, &["init"]);
    assert_eq!(
        len(&ok(&early, "jennydb_query", json!({})).await["items"]),
        0
    );
    early.cancel().await.unwrap();

    // What main already knows, put there through the merge queue.
    cli(admin, &["branch", "create", "seed"]);
    for (text, attrs) in [
        ("Lemma 42 holds for n = 1.", r#"topic="lemma-42""#),
        ("Lemma 42 holds for n = 2.", r#"topic="lemma-42""#),
        ("Lemma 7 is independent of lemma 42.", r#"topic="lemma-7""#),
    ] {
        cli(
            admin,
            &[
                "put", "seed", "--kind", "claim", "--text", text, "--attr", attrs,
            ],
        );
    }
    cli(admin, &["merge", "request", "seed"]);
    assert_eq!(cli(admin, &["merge-worker", "--once"])["processed"], 1);

    let role = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let agent_url = db.conn_string(Some(&role));
    let a = start(Some(&agent_url), Some("a17"), "Test Client").await;

    // ---- look around -------------------------------------------------------------------
    let status = ok(&a, "jennydb_status", json!({})).await;
    assert_eq!(status["agent"], "a17");
    assert_eq!(status["counts"]["nodes"], 3);
    assert_eq!(len(&status["your_branches"]), 0, "looking creates nothing");
    snapshot!("mcp_status", status);

    let known = ok(
        &a,
        "jennydb_query",
        json!({ "ref": "main", "where": { "topic": "lemma-42" } }),
    )
    .await;
    assert_eq!(len(&known["items"]), 2);
    snapshot!("mcp_query", known);
    let n1 = id_of(&known["items"][1]["id"]);
    let n2 = id_of(&known["items"][0]["id"]);
    assert_eq!(known["items"][1]["preview"], "Lemma 42 holds for n = 1.");
    // Defaults: main, 20 per page; pages continue from the cursor.
    assert_eq!(len(&ok(&a, "jennydb_query", json!({})).await["items"]), 3);
    let page = ok(&a, "jennydb_query", json!({ "limit": 2 })).await;
    assert_eq!(len(&page["items"]), 2);
    let rest = ok(
        &a,
        "jennydb_query",
        json!({ "limit": 2, "cursor": page["next_cursor"] }),
    )
    .await;
    assert_eq!(len(&rest["items"]), 1);
    assert_eq!(rest["next_cursor"], Value::Null);
    assert_eq!(
        len(&ok(
            &a,
            "jennydb_query",
            json!({ "kind": "plan", "limit": 1000 })
        )
        .await["items"]),
        0
    );

    // ---- claim the task ----------------------------------------------------------------
    let claim = ok(&a, "jennydb_claim", json!({ "key": "lemma-42" })).await;
    assert_eq!(claim["claimed"], true);
    assert_eq!(claim["holder"], "a17");
    snapshot!("mcp_claim", claim);
    // Someone else asks: an answer, not an error.
    let other_role = db
        .create_login_role("jdb_other", "IN ROLE jennydb_agent")
        .await;
    let other_url = db.conn_string(Some(&other_role));
    let b = start(Some(&other_url), Some("b22"), "Test Client").await;
    let held = ok(
        &b,
        "jennydb_claim",
        json!({ "key": "lemma-42", "ttl_seconds": 60 }),
    )
    .await;
    assert_eq!(held["claimed"], false);
    assert_eq!(held["holder"], "a17");
    assert!(held["expires_at"].is_string());
    assert_eq!(
        ok(
            &b,
            "jennydb_claim",
            json!({ "key": "lemma-42", "release": true })
        )
        .await["released"],
        false,
        "only the holder can release"
    );

    // ---- a branch of one's own ---------------------------------------------------------
    let branch = ok(&a, "jennydb_branch", json!({ "task": "lemma 42" })).await;
    assert_eq!(branch["branch"], "agents/a17/lemma-42");
    assert_eq!(branch["created"], true);
    assert_eq!(branch["head"], status["main_head"]);
    snapshot!("mcp_branch", branch);
    let again = ok(&a, "jennydb_branch", json!({ "task": "lemma-42" })).await;
    assert_eq!(again["created"], false);
    // The first call settled the default; a second branch does not change it.
    let side = ok(
        &a,
        "jennydb_branch",
        json!({ "name": "agents/a17/side", "from": "agents/a17/lemma-42" }),
    )
    .await;
    assert_eq!(side["created"], true);
    assert_eq!(side["default_branch"], "agents/a17/lemma-42");
    assert_eq!(
        ok(&a, "jennydb_status", json!({})).await["your_branches"],
        json!(["agents/a17/lemma-42", "agents/a17/side"])
    );
    let (code, hint) = fails(&a, "jennydb_branch", json!({ "name": "seed" })).await;
    assert_eq!(code, "REF_EXISTS");
    assert!(hint.contains("omit name"), "{hint}");
    // Another database role that calls itself a17 finds the name taken. "Omit name" is
    // what it just did, so the hint says something that helps.
    let squatted = start(Some(&other_url), Some("a17"), "Test Client").await;
    let (code, hint) = fails(&squatted, "jennydb_branch", json!({ "task": "lemma-42" })).await;
    assert_eq!(code, "REF_EXISTS");
    assert!(hint.contains("different task"), "{hint}");
    squatted.cancel().await.unwrap();

    // ---- save three results that cite their sources -----------------------------------
    let put = json!({
        "nodes": [
            {
                "kind": "result",
                "content": "Lemma 42 holds for n = 3, by induction from n = 2.",
                "attrs": { "topic": "lemma-42", "verified": true },
                "derived_from": [n2],
            },
            {
                "kind": "result",
                "content": { "statement": "Lemma 42 holds for all n <= 3", "cases": [1, 2, 3] },
                "derived_from": [&n1[..12], &n2[..12]],
                "path": "lemma-42/summary",
            },
            {
                "kind": "note",
                "content": "The induction step does not depend on lemma 7.",
                "content_type": "text/markdown",
                "derived_from": [n1],
            },
        ],
        "message": "lemma 42 up to n = 3",
        "idempotency_key": "lemma-42-step-1",
    });
    let saved = ok(&a, "jennydb_put", put.clone()).await;
    assert_eq!(saved["branch"], "agents/a17/lemma-42", "the default branch");
    assert_eq!(len(&saved["nodes"]), 3);
    assert!(
        saved["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["deduped"] == false)
    );
    snapshot!("mcp_put", saved);
    // The same call again, as after a lost answer: the same commit, nothing new.
    let retried = ok(&a, "jennydb_put", put.clone()).await;
    assert_eq!(retried["commit"], saved["commit"]);
    // The key again with other content is a mistake, and is not reported as saved.
    let mut other = put.clone();
    other["nodes"][0]["content"] = json!("Something else entirely.");
    let (code, hint) = fails(&a, "jennydb_put", other).await;
    assert_eq!(code, "INVALID_ARGUMENT");
    assert!(hint.contains("idempotency_key"), "{hint}");
    let mut elsewhere = put;
    elsewhere["branch"] = json!("agents/a17/side");
    assert_eq!(
        fails(&a, "jennydb_put", elsewhere).await.0,
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        len(&ok(&a, "jennydb_query", json!({ "ref": "agents/a17/side" })).await["items"]),
        3,
        "nothing reached the other branch"
    );
    assert!(
        retried["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["deduped"] == true)
    );
    let (r1, r2, r3) = (
        id_of(&saved["nodes"][0]["id"]),
        id_of(&saved["nodes"][1]["id"]),
        id_of(&saved["nodes"][2]["id"]),
    );

    // Mistakes in a put say which fact is wrong, and leave nothing behind.
    let (code, hint) = fails(
        &a,
        "jennydb_put",
        json!({ "nodes": [{ "kind": "note" }, { "kind": "note", "derived_from": ["0123456789abcdef"] }] }),
    )
    .await;
    assert_eq!(code, "NODE_NOT_FOUND");
    assert!(hint.contains("jennydb_query"), "{hint}");
    let (code, _) = fails(
        &a,
        "jennydb_put",
        json!({ "nodes": [{ "kind": "Not A Kind", "content": "x" }] }),
    )
    .await;
    assert_eq!(code, "INVALID_ARGUMENT");
    let (code, _) = fails(
        &a,
        "jennydb_put",
        json!({ "nodes": [{ "kind": "note", "content": 42 }] }),
    )
    .await;
    assert_eq!(code, "INVALID_ARGUMENT");
    let (code, _) = fails(
        &a,
        "jennydb_put",
        json!({ "nodes": [{ "kind": "note", "content": "x", "path": "/bad/" }] }),
    )
    .await;
    assert_eq!(code, "INVALID_PATH");
    // SPEC 9.4: 16 MiB of content per call. More is refused by the tool, with the hint,
    // rather than by the transport.
    let (code, hint) = fails(
        &a,
        "jennydb_put",
        json!({ "nodes": [{ "kind": "note", "content": "x".repeat((16 << 20) + 1) }] }),
    )
    .await;
    assert_eq!(code, "PAYLOAD_TOO_LARGE");
    assert_eq!(hint, "Split into batches of at most 100 facts and 16 MiB.");

    // Nobody writes main directly, or someone else's branch.
    let (code, hint) = fails(
        &a,
        "jennydb_put",
        json!({ "branch": "main", "nodes": [{ "kind": "note", "content": "x" }] }),
    )
    .await;
    assert_eq!(code, "REF_PROTECTED");
    assert!(
        hint.contains("jennydb_branch") && hint.contains("jennydb_merge"),
        "{hint}"
    );
    let (code, _) = fails(
        &b,
        "jennydb_put",
        json!({ "branch": "agents/a17/lemma-42", "nodes": [{ "kind": "note", "content": "x" }] }),
    )
    .await;
    assert_eq!(code, "PERMISSION_DENIED");
    let (code, _) = fails(
        &b,
        "jennydb_retract",
        json!({ "branch": "agents/a17/lemma-42", "node_ids": [r3] }),
    )
    .await;
    assert_eq!(code, "PERMISSION_DENIED");
    let (code, _) = fails(
        &a,
        "jennydb_put",
        json!({ "branch": "agents/a17/nowhere", "nodes": [{ "kind": "note", "content": "x" }] }),
    )
    .await;
    assert_eq!(code, "REF_NOT_FOUND");

    // ---- read --------------------------------------------------------------------------
    let read = ok(&a, "jennydb_read", json!({ "node_id": &r1[..10] })).await;
    assert_eq!(
        read["content"],
        "Lemma 42 holds for n = 3, by induction from n = 2."
    );
    assert_eq!(read["truncated"], false);
    assert_eq!(read["node"]["derived_from"], json!([n2]));
    snapshot!("mcp_read", read);
    let cut = ok(&a, "jennydb_read", json!({ "node_id": r1, "max_chars": 8 })).await;
    assert_eq!(cut["content"], "Lemma 42");
    assert_eq!(cut["truncated"], true);
    let whole = ok(
        &a,
        "jennydb_read",
        json!({ "node_id": r1, "max_chars": 8, "full": true }),
    )
    .await;
    assert_eq!(whole["truncated"], false);
    assert_eq!(whole["content"], read["content"]);
    // By path, on the branch that has it. JSON comes back in its canonical form.
    let by_path = ok(
        &a,
        "jennydb_read",
        json!({ "ref": "agents/a17/lemma-42", "path": "lemma-42/summary" }),
    )
    .await;
    assert_eq!(by_path["node"]["id"], json!(r2));
    assert_eq!(by_path["node"]["content_type"], "application/json");
    assert_eq!(
        serde_json::from_str::<Value>(by_path["content"].as_str().unwrap()).unwrap(),
        json!({ "statement": "Lemma 42 holds for all n <= 3", "cases": [1, 2, 3] })
    );
    let (code, hint) = fails(&a, "jennydb_read", json!({ "path": "lemma-42/summary" })).await;
    assert_eq!(code, "NODE_NOT_FOUND", "main does not have it yet");
    assert!(hint.contains("jennydb_query"), "{hint}");
    assert_eq!(
        fails(&a, "jennydb_read", json!({})).await.0,
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        fails(&a, "jennydb_read", json!({ "node_id": r1, "path": "x" }))
            .await
            .0,
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        fails(&a, "jennydb_read", json!({ "node_id": "zz" }))
            .await
            .0,
        "INVALID_ARGUMENT"
    );
    // Text the database cannot store, and a cursor that was never handed out, are the
    // caller's mistakes, not internal errors.
    for (tool, arguments) in [
        ("jennydb_query", json!({ "ref": "ma\u{0}in" })),
        ("jennydb_query", json!({ "kind": "no\u{0}te" })),
        ("jennydb_log", json!({ "ref": "\u{0}" })),
        (
            "jennydb_branch",
            json!({ "name": "x", "from": "ma\u{0}in" }),
        ),
        (
            "jennydb_query",
            json!({ "cursor": format!("9223372036854775807:{r1}") }),
        ),
        ("jennydb_query", json!({ "cursor": format!("-5:{r1}") })),
    ] {
        let (code, _) = fails(&a, tool, arguments.clone()).await;
        assert_eq!(code, "INVALID_ARGUMENT", "{tool} {arguments}");
    }
    // Binary content and content-free facts.
    let extra = ok(
        &a,
        "jennydb_put",
        json!({
            "branch": "agents/a17/side",
            "nodes": [
                { "kind": "blob", "content": { "base64": "/wD+AQ==" }, "content_type": "application/octet-stream" },
                { "kind": "marker", "attrs": { "done": true } },
            ],
        }),
    )
    .await;
    let binary = ok(
        &a,
        "jennydb_read",
        json!({ "node_id": extra["nodes"][0]["id"], "full": true }),
    )
    .await;
    assert_eq!(binary["content"], json!({ "base64": "/wD+AQ==" }));
    let part = ok(
        &a,
        "jennydb_read",
        json!({ "node_id": extra["nodes"][0]["id"], "max_chars": 4 }),
    )
    .await;
    assert_eq!(part["content"], json!({ "base64": "/wD+" }));
    assert_eq!(part["truncated"], true);
    // Binary content stays base64 even when the part returned would be valid text.
    let mixed = ok(
        &a,
        "jennydb_put",
        json!({
            "branch": "agents/a17/side",
            "nodes": [{ "kind": "blob", "content": { "base64": "JVBERi0xLjQKQUFBQUFBQUFBQUFBQUFBQUFBQUH//v0=" } }],
        }),
    )
    .await;
    let start_of_it = ok(
        &a,
        "jennydb_read",
        json!({ "node_id": mixed["nodes"][0]["id"], "max_chars": 16 }),
    )
    .await;
    assert_eq!(
        start_of_it["content"],
        json!({ "base64": "JVBERi0xLjQKQUFB" })
    );
    assert_eq!(start_of_it["truncated"], true);
    let marker = ok(
        &a,
        "jennydb_read",
        json!({ "node_id": extra["nodes"][1]["id"] }),
    )
    .await;
    assert_eq!(marker["content"], Value::Null);
    assert_eq!(marker["node"]["attrs"], json!({ "done": true }));

    // ---- history, differences, provenance ---------------------------------------------
    let log = ok(&a, "jennydb_log", json!({ "ref": "agents/a17/lemma-42" })).await;
    assert_eq!(log["commits"][0]["id"], saved["commit"]);
    assert_eq!(log["commits"][0]["author"], "a17");
    assert_eq!(log["commits"][0]["message"], "lemma 42 up to n = 3");
    snapshot!(
        "mcp_log",
        ok(
            &a,
            "jennydb_log",
            json!({ "ref": "agents/a17/lemma-42", "limit": 1 })
        )
        .await
    );
    assert!(len(&ok(&a, "jennydb_log", json!({})).await["commits"]) >= 2);

    let diff = ok(
        &a,
        "jennydb_diff",
        json!({ "a": "main", "b": "agents/a17/lemma-42" }),
    )
    .await;
    assert_eq!(len(&diff["only_in_a"]), 0);
    assert_eq!(len(&diff["only_in_b"]), 3);
    assert_eq!(diff["path_changes"][0]["path"], "lemma-42/summary");
    assert_eq!(diff["truncated"], false);
    snapshot!("mcp_diff", diff);
    let short = ok(
        &a,
        "jennydb_diff",
        json!({ "a": "main", "b": "agents/a17/lemma-42", "limit": 2 }),
    )
    .await;
    assert_eq!(len(&short["only_in_b"]), 2);
    assert_eq!(short["counts"]["only_in_b"], 3);
    assert_eq!(short["truncated"], true);
    assert_eq!(
        fails(&a, "jennydb_diff", json!({ "a": "main", "b": "nowhere" }))
            .await
            .0,
        "REF_NOT_FOUND"
    );

    let why = ok(&a, "jennydb_why", json!({ "node_id": r2 })).await;
    let tree = why["tree"].as_array().unwrap();
    assert_eq!(tree.len(), 3);
    assert_eq!(tree[0]["depth"], 0);
    assert_eq!(tree[0]["node"]["id"], json!(r2));
    assert_eq!(tree[0]["attestations"][0]["agent"], "a17");
    assert_eq!(tree[0]["attestations"][0]["model"], "test-model");
    let sources: Vec<&Value> = tree[1..].iter().map(|t| &t["node"]["id"]).collect();
    assert!(sources.contains(&&json!(n1)) && sources.contains(&&json!(n2)));
    assert!(tree[1..].iter().all(|t| t["depth"] == 1));
    assert!(
        tree[1..]
            .iter()
            .all(|t| t["attestations"][0]["agent"] == "admin")
    );
    snapshot!(
        "mcp_why",
        ok(&a, "jennydb_why", json!({ "node_id": r1 })).await
    );
    assert_eq!(
        len(&ok(&a, "jennydb_why", json!({ "node_id": r2, "depth": 0 })).await["tree"]),
        1
    );

    // ---- withdraw one ------------------------------------------------------------------
    let retract = ok(
        &a,
        "jennydb_retract",
        json!({ "node_ids": [&r3[..12]], "message": "not needed" }),
    )
    .await;
    assert_eq!(retract["branch"], "agents/a17/lemma-42");
    assert_eq!(retract["retracted"], json!([r3]));
    snapshot!("mcp_retract", retract);
    assert_eq!(
        len(&ok(&a, "jennydb_query", json!({ "ref": "agents/a17/lemma-42" })).await["items"]),
        5,
        "three from main, two of the three saved"
    );
    assert_eq!(
        fails(&a, "jennydb_retract", json!({ "node_ids": [] }))
            .await
            .0,
        "INVALID_ARGUMENT"
    );

    // ---- submit ------------------------------------------------------------------------
    // A branch of one's own that is not protected is merged on the spot.
    let local = ok(
        &a,
        "jennydb_merge",
        json!({ "source": "agents/a17/side", "into": "agents/a17/lemma-42" }),
    )
    .await;
    assert_eq!(local["status"], "done");
    assert_eq!(local["request_id"], Value::Null);
    assert_eq!(local["outcome"], "merged");
    assert!(local["result_commit"].is_string());
    snapshot!("mcp_merge_direct", local);
    let (code, _) = fails(
        &b,
        "jennydb_merge",
        json!({ "source": "agents/a17/side", "into": "agents/a17/lemma-42" }),
    )
    .await;
    assert_eq!(code, "PERMISSION_DENIED");
    assert_eq!(
        fails(&b, "jennydb_merge", json!({})).await.0,
        "INVALID_ARGUMENT",
        "b22 has no branch to submit"
    );

    // Main is protected: the request waits for the merge worker.
    let request = ok(&a, "jennydb_merge", json!({})).await;
    assert_eq!(request["status"], "queued");
    assert_eq!(request["source"], "agents/a17/lemma-42");
    assert_eq!(request["into"], "main");
    snapshot!("mcp_merge", request);
    let request_id = request["request_id"].clone();
    let waiting = ok(
        &a,
        "jennydb_merge_status",
        json!({ "request_id": request_id }),
    )
    .await;
    assert_eq!(waiting["status"], "queued");
    assert_eq!(cli(admin, &["merge-worker", "--once"])["processed"], 1);
    let done = ok(
        &a,
        "jennydb_merge_status",
        json!({ "request_id": request_id }),
    )
    .await;
    assert_eq!(done["status"], "done");
    assert!(done["result_commit"].is_string());
    snapshot!("mcp_merge_status", done);
    assert_eq!(
        fails(&a, "jennydb_merge_status", json!({ "request_id": 999_999 }))
            .await
            .0,
        "INVALID_ARGUMENT"
    );

    // Main now has the two results, with their sources, and not the withdrawn note.
    let results = ok(&b, "jennydb_query", json!({ "kind": "result" })).await;
    assert_eq!(len(&results["items"]), 2);
    let merged = ok(&b, "jennydb_read", json!({ "path": "lemma-42/summary" })).await;
    assert_eq!(merged["node"]["id"], json!(r2));
    assert_eq!(merged["node"]["derived_from"].as_array().unwrap().len(), 2);
    assert_eq!(
        len(&ok(&b, "jennydb_query", json!({ "kind": "note" })).await["items"]),
        0
    );

    // ---- give the task back ------------------------------------------------------------
    let released = ok(
        &a,
        "jennydb_claim",
        json!({ "key": "lemma-42", "release": true }),
    )
    .await;
    assert_eq!(released["released"], true);
    assert_eq!(
        ok(&b, "jennydb_claim", json!({ "key": "lemma-42" })).await["claimed"],
        true
    );

    // ---- with no branch chosen, the first write makes agents/<agent>/<date> -----------
    let first = ok(
        &b,
        "jennydb_put",
        json!({ "nodes": [{ "kind": "note", "content": "b22 was here" }] }),
    )
    .await;
    let made = first["branch"].as_str().unwrap();
    let date = made.strip_prefix("agents/b22/").expect("agents/b22/<date>");
    assert!(
        date.len() == 8 && date.bytes().all(|c| c.is_ascii_digit()),
        "{made}"
    );
    assert_eq!(
        ok(&b, "jennydb_status", json!({})).await["default_branch"],
        made
    );
    // Choosing a branch afterwards says where the earlier work is.
    let chosen = ok(&b, "jennydb_branch", json!({ "task": "later" })).await;
    assert_eq!(chosen["default_branch"], "agents/b22/later");
    assert!(chosen["note"].as_str().unwrap().contains(made), "{chosen}");
    assert!(ok(&b, "jennydb_branch", json!({ "task": "more" })).await["note"].is_null());

    a.cancel().await.unwrap();
    b.cancel().await.unwrap();

    // ---- without JENNYDB_AGENT, the agent is named after the MCP client ---------------
    let c = start(Some(&agent_url), None, "Some Client 2").await;
    let who = ok(&c, "jennydb_status", json!({})).await;
    let name = who["agent"].as_str().unwrap();
    let (base, suffix) = name.rsplit_once('-').unwrap();
    assert_eq!(base, "some-client-2", "{name}");
    assert_eq!(suffix.len(), 6);
    assert_eq!(
        who["default_branch"].as_str().unwrap().split('/').nth(1),
        Some(name)
    );
    c.cancel().await.unwrap();

    // ---- the owner of the database is not given main as a working branch ---------------
    let owner = start(Some(admin), Some("owner"), "Test Client").await;
    let (code, hint) = fails(&owner, "jennydb_branch", json!({ "name": "main" })).await;
    assert_eq!(code, "REF_PROTECTED");
    assert!(hint.contains("Omit name"), "{hint}");
    let own = ok(&owner, "jennydb_branch", json!({})).await;
    assert!(own["branch"].as_str().unwrap().starts_with("agents/owner/"));
    owner.cancel().await.unwrap();

    db.drop().await;
}

/// Requests that the MCP library would drop without an answer, or answer with a
/// protocol error, get a tool result with a hint. Raw lines, because no client library
/// would send them.
#[test]
fn malformed_tool_calls_are_answered() {
    use std::io::{BufRead, BufReader, Write};

    let mut command = Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    let mut child = command
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start jennydb mcp");
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let call = |id: u32, name: &str, arguments: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
        )
    };
    let lines = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"raw","version":"0"}}}"#.to_owned(),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
        call(10, "jennydb_put", &format!(r#"{{"nodes":[{{"kind":"x","content":{deep}}}]}}"#)),
        call(11, "jennydb_query", r#"{"limit":1e999}"#),
        call(12, "jennydb_put", r#"{"nodes":[{"kind":"x","content":"\ud800"}]}"#),
        call(13, "jennydb_put", r#"{"nodes":[{"kind":"x","attrs":{"p":170141183460469231731687303715884105727}}]}"#),
        call(14, "jennydb_status", "[1,2]"),
        call(15, "jennydb_status", r#""text""#),
        r#"{"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"arguments":{}}}"#.to_owned(),
        // In between and afterwards the server still works.
        call(17, "jennydb_status", "{}"),
        r#"{"jsonrpc":"2.0","id":18,"method":"tools/list"}"#.to_owned(),
    ];
    let mut stdin = child.stdin.take().unwrap();
    for line in &lines {
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
    }
    // Invalid UTF-8 cannot be written as a Rust string.
    let mut bytes = br#"{"jsonrpc":"2.0","id":19,"method":"tools/call","params":{"name":"jennydb_status","arguments":{"x":""#.to_vec();
    bytes.extend_from_slice(&[0xff, 0xfe]);
    bytes.extend_from_slice(b"\"}}}\n");
    stdin.write_all(&bytes).unwrap();
    stdin.flush().unwrap();

    // Every request with an id is answered, in any order.
    let mut answers = std::collections::BTreeMap::new();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    while answers.len() < 11 {
        let mut line = String::new();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "the server stopped: {answers:?}"
        );
        let value: Value = serde_json::from_str(&line).expect("one JSON object per line");
        answers.insert(value["id"].as_u64().expect("an id"), value);
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());

    assert!(answers[&1]["result"]["serverInfo"].is_object());
    assert_eq!(
        answers[&18]["result"]["tools"].as_array().unwrap().len(),
        12
    );
    for id in [10, 11, 12, 13, 14, 15, 16, 19] {
        let result = &answers[&id]["result"];
        assert_eq!(result["isError"], true, "{id}: {}", answers[&id]);
        let error = &result["structuredContent"]["error"];
        assert_eq!(error["code"], "INVALID_ARGUMENT", "{id}");
        assert!(!error["hint"].as_str().unwrap().is_empty());
    }
    // A well-formed call still reaches its tool (which has no database to talk to).
    assert_eq!(
        answers[&17]["result"]["structuredContent"]["error"]["code"],
        "CONNECTION_FAILED"
    );
}
