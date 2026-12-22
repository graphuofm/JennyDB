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
                (r#"#[0-9a-f]{8}""#, r#"#[claim]""#),
                (r#""claim_id": "[0-9a-f]{8}""#, r#""claim_id": "[claim]""#),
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
If a fact turns out wrong: save the correction, link it to the wrong fact with jennydb_link (relation supersedes), withdraw the wrong fact with jennydb_retract, and correct what depends on it (jennydb_impact lists that). A link alone does not hide the wrong fact.
All writes are safe to retry. On any error, follow error.hint.";

/// What a model is shown before it has done anything: the instructions and the fourteen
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
            "jennydb_link",
            "jennydb_impact",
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
    let empty = ok(&early, "jennydb_query", json!({ "kind": "claim" })).await;
    assert_eq!(empty["note"], "There are no current facts on main.");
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
    // SPEC A.18: a filter that matches nothing does not read like an empty database.
    let guessed = ok(
        &a,
        "jennydb_query",
        json!({ "where": { "subject": "lemma-42" } }),
    )
    .await;
    assert_eq!(guessed["total"], 0);
    snapshot!("mcp_query_no_match", guessed);
    for filter in [json!({ "kind": "plan" }), json!({ "path_prefix": "x/" })] {
        let empty = ok(&a, "jennydb_query", filter).await;
        assert_eq!(empty["in_use"]["kinds"], guessed["in_use"]["kinds"]);
        assert_eq!(empty["note"], guessed["note"]);
    }
    // The right key with a wrong value: the values in use are listed.
    let near = ok(
        &a,
        "jennydb_query",
        json!({ "where": { "topic": "lemma 42" } }),
    )
    .await;
    assert_eq!(
        near["in_use"]["attr_values"],
        json!({ "topic": ["lemma-7", "lemma-42"] })
    );
    // No note when something matched.
    assert_eq!(known["note"], Value::Null);

    // ---- claim the task ----------------------------------------------------------------
    let claim = ok(&a, "jennydb_claim", json!({ "key": "lemma-42" })).await;
    assert_eq!(claim["claimed"], true);
    let claim_id = claim["claim_id"].as_str().unwrap();
    assert_eq!(claim["holder"], format!("a17#{claim_id}"));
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
    assert_eq!(held["holder"], claim["holder"]);
    assert!(held["expires_at"].is_string());
    assert!(held["note"].as_str().unwrap().starts_with("Another agent"));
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
    let refused = ok(
        &b,
        "jennydb_claim",
        json!({ "key": "lemma-42", "release": true }),
    )
    .await;
    assert_eq!(refused["holder"], held["holder"], "it says who holds it");
    assert!(refused["note"].as_str().unwrap().contains("not yours"));

    // ---- a branch of one's own ---------------------------------------------------------
    let branch = ok(&a, "jennydb_branch", json!({ "task": "lemma 42" })).await;
    assert_eq!(branch["branch"], "agents/a17/lemma-42");
    assert_eq!(branch["created"], true);
    assert_eq!(branch["head"], status["main_head"]);
    snapshot!("mcp_branch", branch);
    let again = ok(&a, "jennydb_branch", json!({ "task": "lemma-42" })).await;
    assert_eq!(again["created"], false);
    // A branch made through another server, under the same name and role, does not
    // touch this server's default. (On this server, a second branch would end the
    // default: see subagents_that_do_not_name_themselves_stay_apart.)
    let elsewhere_server = start(Some(&agent_url), Some("a17"), "Test Client").await;
    let side = ok(
        &elsewhere_server,
        "jennydb_branch",
        json!({ "name": "agents/a17/side", "from": "agents/a17/lemma-42" }),
    )
    .await;
    assert_eq!(side["created"], true);
    assert_eq!(side["default_branch"], "agents/a17/side");
    elsewhere_server.cancel().await.unwrap();
    assert_eq!(
        ok(&a, "jennydb_status", json!({})).await["default_branch"],
        "agents/a17/lemma-42"
    );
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
    // By path, on the branch that has it. JSON comes back as JSON.
    let by_path = ok(
        &a,
        "jennydb_read",
        json!({ "ref": "agents/a17/lemma-42", "path": "lemma-42/summary" }),
    )
    .await;
    assert_eq!(by_path["node"]["id"], json!(r2));
    assert_eq!(by_path["node"]["content_type"], "application/json");
    assert_eq!(
        by_path["content"],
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

    // Main is protected: the request waits for the merge worker. No worker runs yet,
    // so waiting a second ends with the request still queued, and what to do next.
    let request = ok(&a, "jennydb_merge", json!({ "wait_seconds": 1 })).await;
    assert_eq!(request["status"], "queued");
    assert_eq!(request["source"], "agents/a17/lemma-42");
    assert_eq!(request["into"], "main");
    assert_eq!(request["ahead"], 0);
    let note = request["note"].as_str().unwrap();
    assert!(note.contains("jennydb_merge_status"), "{note}");
    snapshot!("mcp_merge", request);
    let request_id = request["request_id"].clone();
    let waiting = ok(
        &a,
        "jennydb_merge_status",
        json!({ "request_id": request_id }),
    )
    .await;
    assert_eq!(waiting["status"], "queued");
    // A worker starts a moment later; jennydb_merge_status waits for it.
    let worker = {
        let admin = admin.to_owned();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            cli(&admin, &["merge-worker", "--once"])
        })
    };
    let done = ok(
        &a,
        "jennydb_merge_status",
        json!({ "request_id": request_id, "wait_seconds": 60 }),
    )
    .await;
    assert_eq!(worker.join().unwrap()["processed"], 1);
    assert_eq!(done["status"], "done");
    assert!(done["result_commit"].is_string());
    assert_eq!(done["outcome"], "fast_forward", "main had not moved");
    assert_eq!(done["conflicts"], json!([]));
    assert_eq!(done["note"], Value::Null);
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
    // Asked again for the same branch: still the default.
    let again = ok(&b, "jennydb_branch", json!({ "task": "later" })).await;
    assert_eq!(again["default_branch"], "agents/b22/later");
    assert!(again["note"].is_null(), "{again}");
    // A second branch may be another agent's on the same server: no default any more.
    let more = ok(&b, "jennydb_branch", json!({ "task": "more" })).await;
    assert_eq!(more["branch"], "agents/b22/more");
    assert_eq!(more["default_branch"], Value::Null);
    let note = more["note"].as_str().unwrap();
    assert!(note.contains("Yours is agents/b22/more"), "{note}");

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

/// Several agents share one connection and one JENNYDB_AGENT, as the subtasks of one
/// session do: each names itself with `agent` and gets its own default branch, its own
/// claims and its own name on what it writes.
#[tokio::test]
async fn agents_sharing_a_connection_are_told_apart() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let admin_url = db.conn_string(None);
    let admin = admin_url.as_str();
    cli(admin, &["init"]);
    let role = db
        .create_login_role("jdb_shared", "IN ROLE jennydb_agent")
        .await;
    let url = db.conn_string(Some(&role));
    let shared = start(Some(&url), Some("dagj"), "Test Client").await;
    let s = &shared;

    // ---- each takes a branch; the first call of each settles its default --------------
    let lead = ok(s, "jennydb_branch", json!({ "task": "dispatch" })).await;
    assert_eq!(lead["default_branch"], "agents/dagj/dispatch");
    let a3 = ok(
        s,
        "jennydb_branch",
        json!({ "task": "final", "agent": "A3" }),
    )
    .await;
    assert_eq!(a3["branch"], "agents/dagj.A3/final");
    assert_eq!(a3["default_branch"], "agents/dagj.A3/final");
    assert!(a3["note"].is_null(), "{a3}");
    let a4 = ok(
        s,
        "jennydb_branch",
        json!({ "task": "final", "agent": "A4" }),
    )
    .await;
    assert_eq!(a4["default_branch"], "agents/dagj.A4/final");
    // The lead's default did not move.
    let status = ok(s, "jennydb_status", json!({})).await;
    assert_eq!(status["agent"], "dagj");
    assert_eq!(status["default_branch"], "agents/dagj/dispatch");
    assert_eq!(status["your_branches"], json!(["agents/dagj/dispatch"]));
    let status = ok(s, "jennydb_status", json!({ "agent": "A3" })).await;
    assert_eq!(status["agent"], "dagj.A3");
    assert_eq!(status["default_branch"], "agents/dagj.A3/final");
    assert_eq!(status["your_branches"], json!(["agents/dagj.A3/final"]));
    // The name as jennydb_status reports it is the same agent.
    let again = ok(s, "jennydb_status", json!({ "agent": "dagj.A3" })).await;
    assert_eq!(again["agent"], "dagj.A3");
    // Before its first jennydb_branch, an agent's default is its own dated branch.
    let fresh = ok(s, "jennydb_status", json!({ "agent": "A5" })).await;
    assert!(
        fresh["default_branch"]
            .as_str()
            .unwrap()
            .starts_with("agents/dagj.A5/"),
        "{fresh}"
    );

    // ---- writes without a branch go to the writer's own default ------------------------
    let put = ok(
        s,
        "jennydb_put",
        json!({ "agent": "A3", "nodes": [{ "kind": "paper_status", "content": "A3 done", "path": "paper/A3/status" }] }),
    )
    .await;
    assert_eq!(put["branch"], "agents/dagj.A3/final");
    let node = id_of(&put["nodes"][0]["id"]);
    let put = ok(
        s,
        "jennydb_put",
        json!({ "agent": "A4", "nodes": [{ "kind": "paper_status", "content": "A4 done" }] }),
    )
    .await;
    assert_eq!(put["branch"], "agents/dagj.A4/final");
    let retracted = ok(
        s,
        "jennydb_retract",
        json!({ "agent": "A4", "node_ids": [id_of(&put["nodes"][0]["id"])] }),
    )
    .await;
    assert_eq!(retracted["branch"], "agents/dagj.A4/final");
    // Who wrote it is on record.
    let why = ok(s, "jennydb_why", json!({ "node_id": node, "agent": "A3" })).await;
    assert_eq!(why["tree"][0]["attestations"][0]["agent"], "dagj.A3");
    // Reading tools take the name too, so every call can carry it.
    let read = ok(
        s,
        "jennydb_read",
        json!({ "ref": "agents/dagj.A3/final", "path": "paper/A3/status", "agent": "A4" }),
    )
    .await;
    assert_eq!(read["content"], "A3 done");
    for (tool, arguments) in [
        ("jennydb_query", json!({ "agent": "A4" })),
        ("jennydb_log", json!({ "agent": "A4" })),
        (
            "jennydb_diff",
            json!({ "a": "main", "b": "agents/dagj.A3/final", "agent": "A4" }),
        ),
    ] {
        ok(s, tool, arguments).await;
    }

    // ---- claims: one name per agent, so the same key is held against the others -------
    let claim = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "agent": "A3" }),
    )
    .await;
    assert_eq!(claim["claimed"], true);
    let holder = claim["holder"].as_str().unwrap();
    assert!(holder.starts_with("dagj.A3#"), "{holder}");
    for other in [
        json!({ "key": "paper/K7", "agent": "A4" }),
        json!({ "key": "paper/K7" }),
        json!({ "key": "paper/K7", "agent": "A3" }),
    ] {
        let held = ok(s, "jennydb_claim", other).await;
        assert_eq!(held["claimed"], false, "{held}");
        assert_eq!(held["holder"], holder);
    }
    // Claiming again with its id extends it; only the holder can give it back.
    let extended = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "agent": "A3", "claim_id": claim["claim_id"] }),
    )
    .await;
    assert_eq!(extended["claimed"], true);
    assert_eq!(extended["holder"], holder);
    let not_mine = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "agent": "A4", "release": true }),
    )
    .await;
    assert_eq!(not_mine["released"], false);
    let mine = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "agent": "A3", "release": true }),
    )
    .await;
    assert_eq!(mine["released"], true);
    let taken = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "agent": "A4" }),
    )
    .await;
    assert!(taken["holder"].as_str().unwrap().starts_with("dagj.A4#"));

    // ---- merge without a source submits the caller's own branch -------------------------
    let merge = ok(
        s,
        "jennydb_merge",
        json!({ "agent": "A3", "wait_seconds": 0 }),
    )
    .await;
    assert_eq!(merge["source"], "agents/dagj.A3/final");
    assert_eq!(merge["status"], "queued");
    let status = ok(
        s,
        "jennydb_merge_status",
        json!({ "request_id": merge["request_id"], "agent": "A3" }),
    )
    .await;
    assert_eq!(status["source"], "agents/dagj.A3/final");
    let merge = ok(s, "jennydb_merge", json!({ "wait_seconds": 0 })).await;
    assert_eq!(merge["source"], "agents/dagj/dispatch");
    // An agent with no branch yet is told so, not given someone else's.
    let (code, hint) = fails(s, "jennydb_merge", json!({ "agent": "A6" })).await;
    assert_eq!(code, "INVALID_ARGUMENT");
    assert!(hint.contains("jennydb_branch"), "{hint}");

    // ---- names that cannot be told apart in a branch name are refused ------------------
    for name in ["春泥C5", "A3 final", "a/b", ".A3"] {
        for tool in ["jennydb_put", "jennydb_query", "jennydb_claim"] {
            let arguments = match tool {
                "jennydb_put" => {
                    json!({ "agent": name, "nodes": [{ "kind": "note", "content": "x" }] })
                }
                "jennydb_claim" => json!({ "agent": name, "key": "k" }),
                _ => json!({ "agent": name }),
            };
            let (code, hint) = fails(s, tool, arguments).await;
            assert_eq!(code, "INVALID_ARGUMENT", "{tool} {name}");
            assert!(hint.contains("Field agent"), "{tool} {name}: {hint}");
        }
    }

    shared.cancel().await.unwrap();
    db.drop().await;
}

/// The same, without `agent`: the subagents of one session share one server and one
/// name, and nothing in their calls tells them apart (SPEC A.8). Nobody's work may end
/// up on another's branch, and a claim must hold against the others.
#[tokio::test]
async fn subagents_that_do_not_name_themselves_stay_apart() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let admin_url = db.conn_string(None);
    cli(admin_url.as_str(), &["init"]);
    let role = db
        .create_login_role("jdb_unnamed", "IN ROLE jennydb_agent")
        .await;
    let url = db.conn_string(Some(&role));
    let shared = start(Some(&url), Some("dagj"), "Test Client").await;
    let s = &shared;

    // ---- the lead takes a branch; a subagent takes another ----------------------------
    let lead = ok(s, "jennydb_branch", json!({ "task": "dispatch" })).await;
    assert_eq!(lead["default_branch"], "agents/dagj/dispatch");
    let sub = ok(s, "jennydb_branch", json!({ "task": "A3-final" })).await;
    assert_eq!(sub["branch"], "agents/dagj/A3-final");
    // Not the lead's branch as its default: no default at all, and why.
    assert_eq!(sub["default_branch"], Value::Null);
    let note = sub["note"].as_str().unwrap();
    assert!(
        note.contains("Yours is agents/dagj/A3-final")
            && note.contains("source \"agents/dagj/A3-final\""),
        "{note}"
    );
    let status = ok(s, "jennydb_status", json!({})).await;
    assert_eq!(status["default_branch"], Value::Null);
    assert!(
        status["note"]
            .as_str()
            .unwrap()
            .contains("name your branch")
    );

    // ---- writes and merges that name no branch are refused, not guessed ----------------
    let note = json!([{ "kind": "note", "content": "A3 done" }]);
    for (tool, arguments, field) in [
        ("jennydb_put", json!({ "nodes": note }), "branch"),
        (
            "jennydb_retract",
            json!({ "node_ids": ["0123456789abcdef"] }),
            "branch",
        ),
        ("jennydb_merge", json!({}), "source"),
    ] {
        let (code, hint) = fails(s, tool, arguments).await;
        assert_eq!(code, "INVALID_ARGUMENT", "{tool}");
        assert!(
            hint.contains(&format!("Field {field}")) && hint.contains("jennydb_branch returned"),
            "{tool}: {hint}"
        );
    }
    let put = ok(
        s,
        "jennydb_put",
        json!({ "branch": "agents/dagj/A3-final", "nodes": note }),
    )
    .await;
    assert_eq!(put["branch"], "agents/dagj/A3-final");
    // "branch" works where "source" is meant.
    let submitted = ok(
        s,
        "jennydb_merge",
        json!({ "branch": "agents/dagj/A3-final", "wait_seconds": 0 }),
    )
    .await;
    assert_eq!(submitted["source"], "agents/dagj/A3-final");
    assert_eq!(submitted["status"], "queued");
    // Nothing reached the lead's branch.
    let diff = ok(
        s,
        "jennydb_diff",
        json!({ "a": "main", "b": "agents/dagj/dispatch" }),
    )
    .await;
    assert_eq!(diff["counts"]["only_in_b"], 0);

    // ---- both write the same path: the second merge says its version did not get in ---
    for (branch, text) in [
        ("agents/dagj/A3-final", "K7: A3's version"),
        ("agents/dagj/dispatch", "K7: the lead's version"),
    ] {
        ok(
            s,
            "jennydb_put",
            json!({ "branch": branch, "nodes": [{ "kind": "paper_status", "content": text, "path": "paper/K7/status" }] }),
        )
        .await;
    }
    ok(
        s,
        "jennydb_merge",
        json!({ "source": "agents/dagj/A3-final", "wait_seconds": 0 }),
    )
    .await;
    let lead_merge = ok(
        s,
        "jennydb_merge",
        json!({ "source": "agents/dagj/dispatch", "wait_seconds": 0 }),
    )
    .await;
    assert_eq!(lead_merge["ahead"], 2);
    cli(admin_url.as_str(), &["merge-worker", "--once"]);
    let report = ok(
        s,
        "jennydb_merge_status",
        json!({ "request_id": lead_merge["request_id"] }),
    )
    .await;
    assert_eq!(report["status"], "done");
    assert_eq!(report["outcome"], "merged");
    assert_eq!(report["conflicts"], json!(["paper/K7/status"]));
    let note = report["note"].as_str().unwrap();
    assert!(
        note.starts_with("Not all of your work reached main")
            && note.contains("paper/K7/status")
            && note.contains("still on agents/dagj/dispatch"),
        "{note}"
    );
    let main = ok(s, "jennydb_read", json!({ "path": "paper/K7/status" })).await;
    assert_eq!(main["content"], "K7: A3's version");
    // The command line says the same.
    let id = report["request_id"].to_string();
    let status = cli(admin_url.as_str(), &["merge", "status", &id]);
    assert_eq!(status["outcome"], "merged");
    assert_eq!(status["conflicts"], json!(["paper/K7/status"]));
    // Submitted again with nothing new: done, and said to have done nothing.
    let again = ok(
        s,
        "jennydb_merge",
        json!({ "source": "agents/dagj/dispatch", "wait_seconds": 0 }),
    )
    .await;
    cli(admin_url.as_str(), &["merge-worker", "--once"]);
    let again = ok(
        s,
        "jennydb_merge_status",
        json!({ "request_id": again["request_id"] }),
    )
    .await;
    assert_eq!(again["outcome"], "already_merged");
    assert!(
        again["note"]
            .as_str()
            .unwrap()
            .starts_with("Nothing to merge")
    );

    // ---- a claim holds against the other subagents under the same name ----------------
    let claim = ok(s, "jennydb_claim", json!({ "key": "paper/K7" })).await;
    assert_eq!(claim["claimed"], true);
    // An hour by default: subtasks often take longer than a few minutes.
    let seconds: f64 = db
        .query("SELECT extract(epoch FROM expires_at - now())::float8 FROM jennydb.leases WHERE key = 'paper/K7'")
        .await[0]
        .get(0);
    assert!((3500.0..=3600.0).contains(&seconds), "{seconds}");
    let claim_id = claim["claim_id"].as_str().unwrap().to_owned();
    assert_eq!(claim["holder"], format!("dagj#{claim_id}"));
    // Everyone can see who holds what.
    let status = ok(s, "jennydb_status", json!({})).await;
    assert_eq!(status["claims_total"], 1);
    assert_eq!(status["claims"][0]["key"], "paper/K7");
    assert_eq!(status["claims"][0]["holder"], claim["holder"]);
    let sibling = ok(s, "jennydb_claim", json!({ "key": "paper/K7" })).await;
    assert_eq!(sibling["claimed"], false);
    assert_eq!(sibling["holder"], claim["holder"]);
    assert!(
        sibling["note"]
            .as_str()
            .unwrap()
            .contains("under your name"),
        "{sibling}"
    );
    // The holder extends it with its id.
    let extended = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "claim_id": claim_id, "ttl_seconds": 3600 }),
    )
    .await;
    assert_eq!(extended["claimed"], true);
    assert_eq!(extended["claim_id"], claim_id.as_str());
    // A wrong id releases nothing; a malformed one is refused.
    let wrong = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "claim_id": "deadbeef", "release": true }),
    )
    .await;
    assert_eq!(wrong["released"], false);
    let (code, hint) = fails(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "claim_id": "a b" }),
    )
    .await;
    assert_eq!(code, "INVALID_ARGUMENT");
    assert!(hint.contains("Field claim_id"), "{hint}");
    let released = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "claim_id": claim_id, "release": true }),
    )
    .await;
    assert_eq!(released["released"], true);
    // Free again: the sibling gets it, with an id of its own.
    let next = ok(s, "jennydb_claim", json!({ "key": "paper/K7" })).await;
    assert_eq!(next["claimed"], true);
    assert_ne!(next["claim_id"], claim_id.as_str());
    // Released by key alone, as agents often do: the claim under this name goes.
    let by_key = ok(
        s,
        "jennydb_claim",
        json!({ "key": "paper/K7", "release": true }),
    )
    .await;
    assert_eq!(by_key["released"], true);

    shared.cancel().await.unwrap();
    db.drop().await;
}

/// Issue log #17, #18, #19, #24, #33, #34: listing many facts. Only the current version
/// of each path, the paths of each fact, a prefix filter, a total, only the fields
/// asked for, and near misses named when a path is wrong.
#[tokio::test]
async fn listings_at_the_scale_of_real_use() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let admin_url = db.conn_string(None);
    cli(admin_url.as_str(), &["init"]);
    let role = db
        .create_login_role("jdb_lister", "IN ROLE jennydb_agent")
        .await;
    let url = db.conn_string(Some(&role));
    let client = start(Some(&url), Some("dagj"), "Test Client").await;
    let s = &client;
    ok(s, "jennydb_branch", json!({ "task": "c5" })).await;
    let put = |nodes: Value| async move { ok(s, "jennydb_put", json!({ "nodes": nodes })).await };
    put(json!([{ "kind": "paper_status", "content": "C5: round 1", "attrs": { "paper": "C5" }, "path": "chunni/C5/status" }])).await;
    put(json!([{ "kind": "paper_status", "content": "C5: round 2", "attrs": { "paper": "C5" }, "path": "chunni/C5/status" }])).await;
    put(json!([
        { "kind": "review_point", "content": "point 1", "path": "chunni/C5/review/1" },
        { "kind": "review_point", "content": "point 2", "path": "chunni/C5/review/2" },
        { "kind": "review_point", "content": "point 3", "path": "chunni/C6/review/1" },
        { "kind": "note", "content": "a note without a path" },
    ]))
    .await;
    let branch = "agents/dagj/c5";

    // The status written twice: only the current version, with its path.
    let status = ok(
        s,
        "jennydb_query",
        json!({ "ref": branch, "kind": "paper_status" }),
    )
    .await;
    assert_eq!(status["total"], 1);
    assert_eq!(len(&status["items"]), 1);
    assert_eq!(status["items"][0]["preview"], "C5: round 2");
    assert_eq!(status["items"][0]["paths"], json!(["chunni/C5/status"]));
    let history = ok(
        s,
        "jennydb_query",
        json!({ "ref": branch, "kind": "paper_status", "include_replaced": true }),
    )
    .await;
    assert_eq!(history["total"], 2);
    assert_eq!(history["items"][1]["paths"], json!([]), "the replaced one");

    // "branch" works where "ref" is meant, as it does in jennydb_put.
    let by_branch = ok(
        s,
        "jennydb_query",
        json!({ "branch": branch, "kind": "paper_status" }),
    )
    .await;
    assert_eq!(by_branch["total"], 1);
    let read = ok(
        s,
        "jennydb_read",
        json!({ "branch": branch, "path": "chunni/C5/status" }),
    )
    .await;
    assert_eq!(read["content"], "C5: round 2");
    assert_eq!(
        len(&ok(s, "jennydb_log", json!({ "branch": branch })).await["commits"]),
        4
    );

    // Everything current: the note without a path stays.
    let current = ok(s, "jennydb_query", json!({ "ref": branch })).await;
    assert_eq!(current["total"], 5);

    // By prefix, with a page smaller than the total.
    let reviews = ok(
        s,
        "jennydb_query",
        json!({ "ref": branch, "path_prefix": "chunni/C5/review/", "limit": 1 }),
    )
    .await;
    assert_eq!(reviews["total"], 2);
    assert_eq!(len(&reviews["items"]), 1);
    assert!(reviews["next_cursor"].is_string());

    // Small answers: chosen fields, short previews.
    let small = ok(
        s,
        "jennydb_query",
        json!({ "ref": branch, "path_prefix": "chunni/", "fields": ["short_id", "paths"] }),
    )
    .await;
    for item in small["items"].as_array().unwrap() {
        let mut keys: Vec<&String> = item.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["paths", "short_id"], "{item}");
    }
    let short = ok(
        s,
        "jennydb_query",
        json!({ "ref": branch, "kind": "note", "preview_chars": 5 }),
    )
    .await;
    assert_eq!(short["items"][0]["preview"], "a not…");
    let none = ok(
        s,
        "jennydb_query",
        json!({ "ref": branch, "kind": "note", "preview_chars": 0 }),
    )
    .await;
    assert_eq!(none["items"][0]["preview"], Value::Null);
    let (code, hint) = fails(s, "jennydb_query", json!({ "fields": ["path"] })).await;
    assert_eq!(code, "INVALID_ARGUMENT");
    assert!(
        hint.contains("Field fields") && hint.contains("paths"),
        "{hint}"
    );

    // A path that is not there: the close ones are named.
    let (code, hint) = fails(
        s,
        "jennydb_read",
        json!({ "ref": branch, "path": "chunni/P5/status" }),
    )
    .await;
    assert_eq!(code, "NODE_NOT_FOUND");
    assert!(hint.contains("chunni/C5/status"), "{hint}");
    let (_, hint) = fails(
        s,
        "jennydb_read",
        json!({ "ref": branch, "path": "nothing/like/it" }),
    )
    .await;
    assert!(hint.contains("path_prefix"), "{hint}");

    // The command line lists the same.
    let listed = cli(
        admin_url.as_str(),
        &["nodes", branch, "--current", "--path-prefix", "chunni/C5/"],
    );
    assert_eq!(listed["total"], 3);
    assert_eq!(cli(admin_url.as_str(), &["nodes", branch])["total"], 6);

    client.cancel().await.unwrap();
    db.drop().await;
}

/// Issue log #16, #25, #29: JSON reads back as JSON and is never cut into text that
/// does not parse without saying so; several paths in one read; a put can cite facts
/// of the same call; text is sent as UTF-8, not escaped.
#[tokio::test]
async fn reading_and_writing_details() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let admin_url = db.conn_string(None);
    cli(admin_url.as_str(), &["init"]);
    let role = db
        .create_login_role("jdb_reader2", "IN ROLE jennydb_agent")
        .await;
    let url = db.conn_string(Some(&role));
    let client = start(Some(&url), Some("dagj"), "Test Client").await;
    let s = &client;
    let branch = ok(s, "jennydb_branch", json!({ "task": "details" })).await["branch"]
        .as_str()
        .unwrap()
        .to_owned();

    // A source and the facts derived from it, in one call.
    let status = json!({ "paper": "C5", "verdict": "赢·有输格", "loss_cells": ["T3", "T7"] });
    let put = ok(
        s,
        "jennydb_put",
        json!({ "nodes": [
            { "kind": "source", "content": "审稿意见原文", "path": "chunni/C5/source" },
            { "kind": "paper_status", "content": status, "derived_from": ["$0"], "path": "chunni/C5/status" },
            { "kind": "review_point", "content": "第 1 条", "derived_from": ["$0", "$1"], "path": "chunni/C5/review/1" },
        ] }),
    )
    .await;
    let source = id_of(&put["nodes"][0]["id"]);
    let status_id = id_of(&put["nodes"][1]["id"]);
    let why = ok(
        s,
        "jennydb_why",
        json!({ "node_id": put["nodes"][2]["id"] }),
    )
    .await;
    let mut cited: Vec<String> = why["tree"][0]["node"]["derived_from"]
        .as_array()
        .unwrap()
        .iter()
        .map(id_of)
        .collect();
    cited.sort();
    let mut expected = [source.clone(), status_id];
    expected.sort();
    assert_eq!(cited, expected);
    for bad in [json!(["$2"]), json!(["$5"]), json!(["$x"])] {
        let (code, hint) = fails(
            s,
            "jennydb_put",
            json!({ "nodes": [
                { "kind": "a", "content": "x" },
                { "kind": "b", "content": "y", "derived_from": bad },
            ] }),
        )
        .await;
        assert_eq!(code, "INVALID_ARGUMENT");
        assert!(hint.contains("$0"), "{hint}");
    }

    // JSON comes back as JSON, with its values as they went in.
    let read = ok(
        s,
        "jennydb_read",
        json!({ "ref": branch, "path": "chunni/C5/status" }),
    )
    .await;
    assert_eq!(read["content"], status);
    assert_eq!(read["truncated"], false);
    // Cut short, it is text that says it does not parse.
    let cut = ok(
        s,
        "jennydb_read",
        json!({ "ref": branch, "path": "chunni/C5/status", "max_chars": 10 }),
    )
    .await;
    assert_eq!(cut["truncated"], true);
    assert!(cut["content"].is_string());
    assert!(
        cut["note"].as_str().unwrap().contains("full: true"),
        "{cut}"
    );

    // Several paths in one call, each with its content or its error.
    let many = ok(
        s,
        "jennydb_read",
        json!({ "ref": branch, "paths": ["chunni/C5/source", "chunni/C5/status", "chunni/P5/status"] }),
    )
    .await;
    let items = many["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["path"], "chunni/C5/source");
    assert_eq!(items[0]["content"], "审稿意见原文");
    assert_eq!(items[1]["content"], status);
    assert_eq!(items[2]["error"]["code"], "NODE_NOT_FOUND");
    assert!(
        items[2]["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("chunni/C5/status")
    );
    let (code, _) = fails(s, "jennydb_read", json!({ "path": "a", "paths": ["b"] })).await;
    assert_eq!(code, "INVALID_ARGUMENT");
    let too_many: Vec<String> = (0..51).map(|i| format!("p/{i}")).collect();
    let (code, hint) = fails(s, "jennydb_read", json!({ "paths": too_many })).await;
    assert_eq!(code, "INVALID_ARGUMENT");
    assert!(hint.contains("50"), "{hint}");

    // On the wire, the text is UTF-8: no \u escapes to pay for.
    let result = s
        .call_tool(
            CallToolRequestParams::new("jennydb_read".to_owned()).with_arguments(
                json!({ "ref": branch, "path": "chunni/C5/source" })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .unwrap();
    let text = serde_json::to_value(&result).unwrap()["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        text.contains("审稿意见原文") && !text.contains("\\u"),
        "{text}"
    );

    client.cancel().await.unwrap();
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
        14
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

/// Issue log #28, #31, #32: over `ssh host jennydb mcp`, a connection that carries
/// nothing for a while is dropped on the way, and the next call fails with
/// "Connection closed". The server pings the client now and then; the client's
/// answers are swallowed, and the server goes on as before.
#[test]
fn quiet_connections_are_kept_open() {
    use std::io::{BufRead, BufReader, Write};

    let mut command = Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    let mut child = command
        .env("JENNYDB_MCP_KEEPALIVE_SECONDS", "1")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start jennydb mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |line: &str| {
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    };
    let mut next = || {
        let mut line = String::new();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "the server stopped"
        );
        serde_json::from_str::<Value>(&line).expect("one JSON object per line")
    };
    send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"raw","version":"0"}}}"#,
    );
    assert_eq!(next()["id"], 1);
    send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

    // Two pings in a row, each answered as a client would.
    for _ in 0..2 {
        let ping = next();
        assert_eq!(ping["method"], "ping", "{ping}");
        let id = ping["id"].as_str().expect("a string id");
        assert!(id.starts_with("jennydb-keepalive-"), "{id}");
        send(&format!(r#"{{"jsonrpc":"2.0","id":"{id}","result":{{}}}}"#));
    }
    // The answers did not upset anything: the next request is answered.
    send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    loop {
        let message = next();
        if message["method"] == "ping" {
            continue;
        }
        assert_eq!(message["id"], 2, "{message}");
        assert_eq!(message["result"]["tools"].as_array().unwrap().len(), 14);
        break;
    }
    child.kill().unwrap();
    child.wait().unwrap();
}

/// The 2026-07-28 protocol has no initialize: the client says who it is in each
/// request's _meta. Without JENNYDB_AGENT, the agent is still named after it.
#[tokio::test]
async fn the_client_is_named_without_initialize() {
    use std::io::{BufRead, BufReader, Write};

    let Some(db) = TestDb::create().await else {
        return;
    };
    let admin_url = db.conn_string(None);
    cli(admin_url.as_str(), &["init"]);
    let mut command = Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    let mut child = command
        .env("JENNYDB_URL", &admin_url)
        .env("JENNYDB_MCP_KEEPALIVE_SECONDS", "0")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start jennydb mcp");
    let mut stdin = child.stdin.take().unwrap();
    let meta = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"Some Client 3","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}"#;
    let call = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"jennydb_status","arguments":{{}},{meta}}}}}"#
    );
    stdin.write_all(call.as_bytes()).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let answer: Value = serde_json::from_str(&line).unwrap();
    let agent = answer["result"]["structuredContent"]["data"]["agent"]
        .as_str()
        .unwrap_or_else(|| panic!("{answer}"))
        .to_owned();
    assert!(agent.starts_with("some-client-3-"), "{agent}");
    drop(stdin);
    child.kill().unwrap();
    child.wait().unwrap();
    db.drop().await;
}

/// Runs `jennydb hook <args>` with `input` on standard input, as Claude Code does.
/// Returns the exit code, standard output and standard error.
fn hook(url: Option<&str>, args: &[&str], input: &Value) -> (i32, String, String) {
    use std::io::Write;
    let mut command = Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    if let Some(url) = url {
        command.env("JENNYDB_URL", url);
    }
    let mut child = command
        .env("JENNYDB_AGENT", "dagj")
        .arg("hook")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run jennydb hook");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// SPEC A.14: Claude Code's hooks know which subagent calls, where MCP does not. `tag`
/// names the caller in its JennyDB calls; `record` keeps what each agent did on its own
/// branch; jennydb_why leads from a fact to that branch.
#[tokio::test]
async fn hooks_record_who_did_what() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let admin_url = db.conn_string(None);
    cli(admin_url.as_str(), &["init"]);
    let role = db
        .create_login_role("jdb_hooks", "IN ROLE jennydb_agent")
        .await;
    let url = db.conn_string(Some(&role));
    let session = "3e2fb876-757c-44c5-b024-5d54a04952ae";
    let sub = json!({ "session_id": session, "agent_id": "a01fb885c63771bb6", "agent_type": "general-purpose", "model": "claude-haiku-5-5" });
    let with = |extra: Value| {
        let mut input = sub.clone();
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        input
    };
    let label = "general-purpose-a01fb885c63771bb6";

    // ---- tag: the caller's id goes into the JennyDB call, nothing else is touched ------
    let call = with(json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "mcp__jennydb__jennydb_put",
        "tool_use_id": "toolu_1",
        "tool_input": { "nodes": [{ "kind": "paper_status", "content": "C5 done" }], "branch": "agents/dagj.general-purpose-a01fb885c63771bb6/c5" },
    }));
    let (code, out, _) = hook(None, &["tag"], &call);
    assert_eq!(code, 0);
    let answer: Value = serde_json::from_str(&out).unwrap();
    let tagged = answer["hookSpecificOutput"]["updatedInput"].clone();
    assert_eq!(tagged["agent"], label);
    assert_eq!(tagged["nodes"], call["tool_input"]["nodes"]);
    let (code, out, _) = hook(
        None,
        &["tag"],
        &with(json!({ "tool_name": "Bash", "tool_input": { "command": "ls" } })),
    );
    assert_eq!((code, out.as_str()), (0, ""), "other tools are left alone");
    let (code, out, _) = hook(None, &["tag"], &json!("garbage"));
    assert_eq!((code, out.as_str()), (0, ""));

    // ---- the tagged call, as the MCP server gets it --------------------------------------
    let client = start(Some(&url), Some("dagj"), "Test Client").await;
    let s = &client;
    let mut arguments = tagged.clone();
    arguments.as_object_mut().unwrap().remove("branch");
    ok(s, "jennydb_branch", json!({ "task": "c5", "agent": label })).await;
    let put = ok(s, "jennydb_put", arguments).await;
    assert_eq!(put["branch"], format!("agents/dagj.{label}/c5"));
    let fact = id_of(&put["nodes"][0]["id"]);

    // ---- record: what the agent did, on runs/<label> ------------------------------------
    let tool_call = with(json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_use_id": "toolu_2",
        "tool_input": { "command": "python eval.py --paper C5" },
        "tool_response": { "stdout": "x".repeat(100_000), "exit_code": 0 },
    }));
    for _ in 0..2 {
        // Twice: a hook that runs again records nothing new.
        let (code, out, err) = hook(Some(&url), &["record"], &tool_call);
        assert_eq!((code, out.as_str()), (0, ""), "{err}");
        assert!(err.is_empty(), "{err}");
    }
    let report = with(json!({
        "hook_event_name": "SubagentStop",
        "prompt_id": "p1",
        "last_assistant_message": "C5: 赢·有输格 (T3).",
    }));
    assert_eq!(hook(Some(&url), &["record"], &report).0, 0);
    let main_call = json!({
        "hook_event_name": "PostToolUse", "session_id": session, "tool_name": "Agent",
        "tool_use_id": "toolu_0", "tool_input": { "prompt": "Evaluate C5" }, "tool_response": "done",
    });
    assert_eq!(hook(Some(&url), &["record"], &main_call).0, 0);

    let run = format!("runs/{label}");
    let calls = ok(
        s,
        "jennydb_query",
        json!({ "ref": run, "kind": "tool_call" }),
    )
    .await;
    assert_eq!(calls["total"], 1);
    let attrs = &calls["items"][0]["attrs"];
    assert_eq!(attrs["agent_id"], "a01fb885c63771bb6");
    assert_eq!(attrs["agent_type"], "general-purpose");
    assert_eq!(attrs["tool_name"], "Bash");
    assert_eq!(attrs["session_id"], session);
    let call = ok(
        s,
        "jennydb_read",
        json!({ "node_id": calls["items"][0]["id"], "full": true }),
    )
    .await;
    assert_eq!(
        call["content"]["tool_input"]["command"],
        "python eval.py --paper C5"
    );
    assert_eq!(
        call["content"]["tool_response"]["clipped"], true,
        "100 KB is clipped"
    );
    let reports = ok(
        s,
        "jennydb_query",
        json!({ "ref": run, "kind": "agent_report" }),
    )
    .await;
    assert_eq!(
        reports["items"][0]["preview"],
        r#"{"message":"C5: 赢·有输格 (T3)."}"#
    );
    let log = ok(s, "jennydb_log", json!({ "ref": run })).await;
    assert_eq!(log["commits"][0]["author"], format!("dagj.{label}"));
    let main_run = ok(
        s,
        "jennydb_query",
        json!({ "ref": "runs/main-3e2fb876757c" }),
    )
    .await;
    assert_eq!(main_run["total"], 1);

    // ---- from the fact to its author, and to what the author did -------------------------
    let why = ok(s, "jennydb_why", json!({ "node_id": fact })).await;
    let attestation = &why["tree"][0]["attestations"][0];
    assert_eq!(attestation["agent"], format!("dagj.{label}"));
    assert_eq!(attestation["run"], run);
    let why = cli(admin_url.as_str(), &["why", &fact]);
    assert_eq!(why["tree"][0]["attestations"][0]["run"], run.as_str());

    // ---- without a database, the hook still succeeds, and says why on stderr -------------
    let (code, out, err) = hook(None, &["record"], &tool_call);
    assert_eq!((code, out.as_str()), (0, ""));
    assert!(err.contains("CONNECTION_FAILED"), "{err}");

    // ---- settings to paste --------------------------------------------------------------
    let (code, out, _) = hook(
        None,
        &[
            "settings",
            "--ssh",
            "me@server",
            "--env",
            "JENNYDB_AGENT=dagj",
        ],
        &json!({}),
    );
    assert_eq!(code, 0);
    let settings: Value = serde_json::from_str(&out).unwrap();
    assert!(
        settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .starts_with("ssh -T")
    );

    client.cancel().await.unwrap();
    db.drop().await;
}

/// SPEC A.15: one agent finds that a fact is wrong, records why with a link, and sees
/// everything that depends on it and who wrote it.
#[tokio::test]
async fn wrong_facts_are_traced_with_links_and_impact() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    cli(db.conn_string(None).as_str(), &["init"]);
    let role = db
        .create_login_role("jdb_links", "IN ROLE jennydb_agent")
        .await;
    let url = db.conn_string(Some(&role));
    let a17 = start(Some(&url), Some("a17"), "Test Client").await;
    let b9 = start(Some(&url), Some("b9"), "Test Client").await;

    let mine = ok(&a17, "jennydb_branch", json!({ "task": "lemma" })).await["branch"].clone();
    let put = ok(
        &a17,
        "jennydb_put",
        json!({ "nodes": [
            { "kind": "fact", "content": "f(0) = 1" },
            { "kind": "lemma", "content": "f is never 0", "derived_from": ["$0"] },
            { "kind": "result", "content": "g = 1/f is defined everywhere", "derived_from": ["$1"] },
        ]}),
    )
    .await;
    let ids: Vec<String> = put["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| id_of(&n["id"]))
        .collect();
    let (fact, lemma, result) = (&ids[0], &ids[1], &ids[2]);

    // Another agent finds a counterexample and links it to the lemma.
    ok(&b9, "jennydb_branch", json!({ "task": "check" })).await;
    let counter = id_of(
        &ok(
            &b9,
            "jennydb_put",
            json!({ "nodes": [{ "kind": "fact", "content": "f(2) = 0" }] }),
        )
        .await["nodes"][0]["id"],
    );
    let link = ok(
        &b9,
        "jennydb_link",
        json!({ "from": &counter[..12], "to": &lemma[..12], "relation": "contradicts", "note": "f(2) = 0, so the lemma is false" }),
    )
    .await;
    assert_eq!(link["link"]["deduped"], false);
    assert_eq!(link["link"]["from"], json!(counter));
    assert_eq!(link["link"]["to"], json!(lemma));
    let again = ok(
        &b9,
        "jennydb_link",
        json!({ "from": counter, "to": lemma, "relation": "contradicts", "note": "f(2) = 0, so the lemma is false" }),
    )
    .await;
    assert_eq!(
        again["link"]["deduped"], true,
        "the same link is stored once"
    );
    assert_eq!(again["link"]["id"], link["link"]["id"]);

    // What depends on the lemma, judged on a17's branch.
    let impact = ok(
        &a17,
        "jennydb_impact",
        json!({ "node_id": &lemma[..12], "ref": mine }),
    )
    .await;
    assert_eq!(impact["total"], 2);
    assert_eq!(impact["node"]["id"], json!(lemma));
    assert_eq!(impact["node"]["written_by"][0]["agent"], "a17");
    let dependents = impact["dependents"].as_array().unwrap();
    assert_eq!(dependents.len(), 1);
    assert_eq!(dependents[0]["id"], json!(result));
    assert_eq!(dependents[0]["on_ref"], true);
    let links = impact["links"].as_array().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["relation"], "contradicts");
    assert_eq!(links[0]["from"], json!(counter));
    assert_eq!(links[0]["on_ref"], false, "the link is on b9's branch only");
    assert_eq!(links[0]["written_by"][0]["agent"], "b9");
    assert_eq!(links[0]["note"], "f(2) = 0, so the lemma is false");
    snapshot!("mcp_impact", impact);

    // From the fact, two levels down; one level stops at the lemma.
    let from_fact = ok(
        &a17,
        "jennydb_impact",
        json!({ "node_id": fact, "ref": mine }),
    )
    .await;
    assert_eq!(from_fact["total"], 3);
    let shallow = ok(
        &a17,
        "jennydb_impact",
        json!({ "node_id": fact, "ref": mine, "depth": 1 }),
    )
    .await;
    assert_eq!(shallow["total"], 1);
    let limited = ok(
        &a17,
        "jennydb_impact",
        json!({ "node_id": fact, "ref": mine, "limit": 1 }),
    )
    .await;
    assert_eq!(
        (len(&limited["dependents"]), limited["truncated"].clone()),
        (1, json!(true))
    );
    let none = ok(&a17, "jennydb_impact", json!({ "node_id": result })).await;
    assert_eq!(none["total"], 0);
    assert!(
        none["note"]
            .as_str()
            .unwrap()
            .starts_with("Nothing is derived")
    );

    // Links are facts: listed by kind, retracted like any other.
    let listed = ok(
        &b9,
        "jennydb_query",
        json!({ "ref": "agents/b9/check", "kind": "link", "fields": ["id", "attrs", "derived_from"] }),
    )
    .await;
    assert_eq!(
        listed["items"][0]["attrs"],
        json!({ "relation": "contradicts" })
    );
    assert_eq!(listed["items"][0]["derived_from"], json!([counter, lemma]));

    // Mistakes are explained.
    let (code, hint) = fails(
        &b9,
        "jennydb_link",
        json!({ "from": lemma, "to": lemma, "relation": "supports" }),
    )
    .await;
    assert_eq!(code, "INVALID_ARGUMENT");
    assert!(hint.contains("to"), "{hint}");
    let (code, _) = fails(
        &b9,
        "jennydb_link",
        json!({ "from": counter, "to": lemma, "relation": "Contradicts!" }),
    )
    .await;
    assert_eq!(code, "INVALID_ARGUMENT");
    let (is_error, envelope) = call(
        &b9,
        "jennydb_link",
        json!({ "from": counter, "to": "deadbeefdeadbeef", "relation": "supports" }),
    )
    .await;
    assert!(is_error);
    assert_eq!(envelope["error"]["code"], "NODE_NOT_FOUND");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("to: "),
        "{envelope}"
    );
    a17.cancel().await.unwrap();
    b9.cancel().await.unwrap();
}

/// SPEC A.16: an agent limited by access rules sees what it may do, and a refusal says
/// which names would work.
#[tokio::test]
async fn agents_see_their_access_rules() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let owner = db.conn_string(None);
    cli(owner.as_str(), &["init"]);
    let role = db
        .create_login_role("jdb_ruled", "IN ROLE jennydb_agent")
        .await;
    cli(
        owner.as_str(),
        &["access", "grant", &role, "branch", "teams/a/*"],
    );
    cli(
        owner.as_str(),
        &["access", "grant", &role, "merge", "teams/a/main"],
    );
    let agent = start(
        Some(&db.conn_string(Some(&role))),
        Some("a17"),
        "Test Client",
    )
    .await;

    let status = ok(&agent, "jennydb_status", json!({})).await;
    assert_eq!(
        status["access"],
        json!({ "branch": ["teams/a/*"], "merge": ["teams/a/main"] })
    );
    // The usual agents/<agent>/<task> is not covered: the hint says what is.
    let (code, hint) = fails(&agent, "jennydb_branch", json!({ "task": "lemma" })).await;
    assert_eq!(code, "PERMISSION_DENIED");
    assert!(hint.contains("teams/a/*"), "{hint}");
    assert!(hint.contains("full name"), "{hint}");
    let made = ok(&agent, "jennydb_branch", json!({ "name": "teams/a/lemma" })).await;
    assert_eq!(made["branch"], "teams/a/lemma");
    ok(
        &agent,
        "jennydb_put",
        json!({ "nodes": [{ "kind": "note", "content": "x" }] }),
    )
    .await;
    let (code, hint) = fails(&agent, "jennydb_merge", json!({ "wait_seconds": 0 })).await;
    assert_eq!(code, "PERMISSION_DENIED");
    assert!(hint.contains("teams/a/main"), "{hint}");
    agent.cancel().await.unwrap();
}

/// SPEC A.21: correcting a fact the way the instructions say leaves nothing that still
/// looks current, in listings, in the impact of the wrong fact, or when it is read.
#[tokio::test]
async fn corrected_facts_do_not_look_current() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let url = db.conn_string(None);
    cli(&url, &["init"]);
    let a = start(Some(&url), Some("a17"), "Test Client").await;
    let mine = ok(&a, "jennydb_branch", json!({ "task": "fix" })).await["branch"].clone();
    let put = |nodes: Value| ok(&a, "jennydb_put", json!({ "nodes": nodes }));
    let first = put(json!([
        { "kind": "finding", "content": "61 - 44 = 27" },
        { "kind": "summary", "content": "about 27", "attrs": { "stage": "draft" }, "path": "roof/summary", "derived_from": ["$0"] },
    ]))
    .await;
    let (wrong, old) = (
        id_of(&first["nodes"][0]["id"]),
        id_of(&first["nodes"][1]["id"]),
    );

    let read = ok(&a, "jennydb_read", json!({ "node_id": wrong, "ref": mine })).await;
    assert_eq!(read["withdrawn"], Value::Null, "nothing to say yet: {read}");
    assert_eq!(read["note"], Value::Null);

    let second = put(json!([
        { "kind": "finding", "content": "61 - 44 = 17" },
        { "kind": "summary", "content": "about 17", "path": "roof/summary", "derived_from": ["$0"] },
    ]))
    .await;
    let right = id_of(&second["nodes"][0]["id"]);
    ok(
        &a,
        "jennydb_link",
        json!({ "from": right, "to": wrong, "relation": "supersedes" }),
    )
    .await;
    ok(&a, "jennydb_retract", json!({ "node_ids": [wrong] })).await;

    let impact = ok(
        &a,
        "jennydb_impact",
        json!({ "node_id": wrong, "ref": mine }),
    )
    .await;
    let dependent = &impact["dependents"][0];
    assert_eq!(dependent["id"], json!(old));
    assert_eq!(dependent["on_ref"], true);
    assert_eq!(dependent["replaced"], true, "already corrected: {impact}");
    assert_eq!(impact["links"][0]["replaced"], false);

    let read = ok(&a, "jennydb_read", json!({ "node_id": wrong, "ref": mine })).await;
    assert_eq!(read["withdrawn"], true);
    assert_eq!(read["content"], "61 - 44 = 27", "history is kept");
    assert!(read["note"].as_str().unwrap().contains("withdrawn"));
    // A filter that only the old version matches says so.
    let stale = ok(
        &a,
        "jennydb_query",
        json!({ "ref": mine, "where": { "stage": "draft" } }),
    )
    .await;
    assert_eq!(stale["total"], 0);
    assert!(
        stale["note"].as_str().unwrap().contains("include_replaced"),
        "{stale}"
    );
    let read = ok(&a, "jennydb_read", json!({ "node_id": old, "ref": mine })).await;
    assert_eq!(read["replaced"], true);
    let read = ok(
        &a,
        "jennydb_read",
        json!({ "paths": ["roof/summary"], "ref": mine }),
    )
    .await;
    assert_eq!(read["items"][0]["content"], "about 17");
    assert_eq!(read["items"][0]["replaced"], Value::Null);
    a.cancel().await.unwrap();
    db.drop().await;
}
