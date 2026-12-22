//! T13: every command, as a real process against a real Postgres. `--json` output is
//! locked with snapshots (ids, times and role names are masked); exit codes follow
//! SPEC 8.3.

use std::io::Write;
use std::process::{Command, Output, Stdio};

use jennydb_store::testing::TestDb;
use serde_json::Value;

/// Runs `jennydb --json <args>` as `agent`, optionally with standard input.
fn run(url: &str, agent: &str, args: &[&str], stdin: Option<&[u8]>) -> (i32, Value, Output) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    command
        .env("JENNYDB_URL", url)
        .env("JENNYDB_AGENT", agent)
        .env("JENNYDB_MODEL", "test-model");
    command
        .arg("--json")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("run jennydb");
    if let Some(bytes) = stdin {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    } else {
        drop(child.stdin.take());
    }
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let value: Value =
        serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("{args:?}: {e}: {text}"));
    (output.status.code().unwrap(), value, output)
}

/// Runs a command that must succeed and returns its `data`.
fn ok(url: &str, args: &[&str]) -> Value {
    let (code, value, output) = run(url, "tester", args, None);
    assert_eq!(
        code,
        0,
        "{args:?}: {value} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(value["ok"], true, "{args:?}");
    value["data"].clone()
}

/// Runs a command that must fail; returns the exit code and the error code.
fn fails(url: &str, agent: &str, args: &[&str]) -> (i32, String) {
    let (code, value, _) = run(url, agent, args, None);
    assert_eq!(value["ok"], false, "{args:?}: {value}");
    let error = &value["error"];
    assert!(
        !error["hint"].as_str().unwrap_or("").is_empty(),
        "every error has a hint: {value}"
    );
    (code, error["code"].as_str().unwrap().to_owned())
}

/// Text output (no --json).
fn text(url: &str, args: &[&str]) -> (i32, Vec<u8>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    let output = command
        .env("JENNYDB_URL", url)
        .env("JENNYDB_AGENT", "tester")
        .args(args)
        .output()
        .unwrap();
    (output.status.code().unwrap(), output.stdout)
}

/// Locks a JSON value as a snapshot, with everything that changes between runs masked.
macro_rules! snapshot {
    ($name:expr, $value:expr) => {
        insta::with_settings!({
            filters => vec![
                (r"[0-9a-f]{64}", "[id]"),
                (r#""short_id": "[0-9a-f]{12}""#, r#""short_id": "[short]""#),
                (r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z", "[time]"),
                (r#""(owner|db_user)": "[^"]*""#, r#""$1": "[role]""#),
                (r#""next_cursor": "\d+:\[id\]""#, r#""next_cursor": "[cursor]""#),
                (r#""version": "\d+\.\d+\.\d+""#, r#""version": "[version]""#),
            ],
            prepend_module_to_snapshot => false,
        }, {
            insta::assert_json_snapshot!($name, $value);
        });
    };
}

fn id_of(value: &Value) -> String {
    value.as_str().expect("an id").to_owned()
}

#[tokio::test]
async fn every_command_in_an_everyday_flow() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let url = db.conn_string(None);
    let u = url.as_str();
    let dir = std::env::temp_dir().join(format!("jennydb-cli-test-{}", db.name));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path.to_str().unwrap().to_owned()
    };

    ok(u, &["init"]);

    // ---- branches ----------------------------------------------------------------------
    snapshot!(
        "branch_create",
        ok(u, &["branch", "create", "agents/t/work", "--ttl-days", "3"])
    );
    assert_eq!(
        ok(u, &["branch", "create", "agents/t/work"])["created"],
        false,
        "creating again returns it"
    );
    ok(
        u,
        &[
            "branch",
            "create",
            "agents/t/other",
            "--from",
            "agents/t/work",
        ],
    );
    snapshot!(
        "branch_list",
        ok(u, &["branch", "list", "--prefix", "agents/"])
    );
    let page = ok(u, &["branch", "list", "--limit", "2"]);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    let next = page["next_cursor"].as_str().unwrap().to_owned();
    assert_eq!(
        ok(u, &["branch", "list", "--limit", "2", "--cursor", &next])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // ---- put ---------------------------------------------------------------------------
    let put = ok(
        u,
        &[
            "put",
            "agents/t/work",
            "--kind",
            "lemma",
            "--text",
            "n + 0 = n",
            "--attr",
            "verified=true",
            "--attr",
            "statement=add_zero",
            "--attr",
            "steps=3",
            "-m",
            "first lemma",
        ],
    );
    snapshot!("put", put);
    let lemma = id_of(&put["nodes"][0]["id"]);
    // The same content again is deduplicated.
    let again = ok(
        u,
        &[
            "put",
            "agents/t/work",
            "--kind",
            "lemma",
            "--text",
            "n + 0 = n",
            "--attr",
            "verified=true",
            "--attr",
            "statement=add_zero",
            "--attr",
            "steps=3",
        ],
    );
    assert_eq!(
        (
            again["nodes"][0]["id"].clone(),
            again["nodes"][0]["deduped"].clone()
        ),
        (Value::String(lemma.clone()), Value::Bool(true))
    );
    // From a file (binary), from standard input, and derived from an id prefix.
    let binary = file("blob.bin", &[0u8, 255, 1, 254]);
    let from_file = ok(
        u,
        &["put", "agents/t/work", "--kind", "blob", "--file", &binary],
    );
    let (code, piped, _) = run(
        u,
        "tester",
        &[
            "put",
            "agents/t/work",
            "--kind",
            "theorem",
            "--content-type",
            "text/plain",
            "--from",
            &lemma[..10],
            "-",
        ],
        Some(b"a + b = b + a"),
    );
    assert_eq!(code, 0, "{piped}");
    let theorem = id_of(&piped["data"]["nodes"][0]["id"]);
    // A node with no content at all.
    ok(u, &["put", "agents/t/work", "--kind", "marker"]);

    // ---- import ------------------------------------------------------------------------
    let lines = format!(
        "{}\n\n{}\n{}\n",
        r#"{"kind": "note", "content": "plain text", "attrs": {"n": 1}}"#,
        format_args!(
            r#"{{"kind": "tool_call", "content": {{"tool": "search", "output": "{}"}}, "path": "plan/current", "derived_from": ["{}"]}}"#,
            "z".repeat(1500),
            &lemma[..12]
        ),
        r#"{"kind": "blob", "content": {"base64": "AAEC"}, "content_type": "application/x-test"}"#
    );
    let imported = ok(
        u,
        &[
            "import",
            "agents/t/work",
            &file("facts.jsonl", lines.as_bytes()),
            "-m",
            "bulk",
        ],
    );
    snapshot!("import", imported);
    let tool_call = id_of(&imported["nodes"][1]["id"]);

    // ---- get / cat ---------------------------------------------------------------------
    snapshot!("get", ok(u, &["get", &lemma]));
    let full = ok(u, &["get", &theorem[..9], "--full"]);
    assert_eq!(full["content"], "a + b = b + a");
    assert_eq!(full["node"]["derived_from"][0], lemma.as_str());
    let binary_node = id_of(&from_file["nodes"][0]["id"]);
    assert_eq!(
        ok(u, &["get", &binary_node, "--full"])["content"],
        serde_json::json!({ "base64": "AP8B/g==" })
    );
    assert_eq!(
        ok(u, &["get", &binary_node])["node"]["preview"],
        Value::Null
    );
    // cat writes the bytes as they are; split JSON comes back whole, in canonical form.
    assert_eq!(text(u, &["cat", &binary_node]), (0, vec![0u8, 255, 1, 254]));
    let (_, json_out) = text(u, &["cat", &tool_call]);
    assert_eq!(
        json_out,
        format!(r#"{{"output":"{}","tool":"search"}}"#, "z".repeat(1500)).into_bytes()
    );
    assert_eq!(ok(u, &["cat", &lemma])["content"], "n + 0 = n");

    // ---- nodes -------------------------------------------------------------------------
    snapshot!(
        "nodes_filtered",
        ok(
            u,
            &[
                "nodes",
                "agents/t/work",
                "--kind",
                "lemma",
                "--where",
                r#"{"verified": true}"#
            ]
        )
    );
    let first_page = ok(u, &["nodes", "agents/t/work", "--limit", "3"]);
    assert_eq!(first_page["items"].as_array().unwrap().len(), 3);
    let cursor = first_page["next_cursor"].as_str().unwrap().to_owned();
    let second_page = ok(
        u,
        &[
            "nodes",
            "agents/t/work",
            "--limit",
            "50",
            "--cursor",
            &cursor,
        ],
    );
    assert_eq!(
        second_page["items"].as_array().unwrap().len(),
        4,
        "7 nodes in all"
    );
    assert_eq!(
        ok(u, &["nodes", "main"])["items"].as_array().unwrap().len(),
        0
    );

    // ---- paths -------------------------------------------------------------------------
    snapshot!(
        "path_get",
        ok(u, &["path", "get", "agents/t/work", "plan/current"])
    );
    snapshot!(
        "path_set",
        ok(
            u,
            &[
                "path",
                "set",
                "agents/t/work",
                "plan/current",
                &theorem,
                "-m",
                "new plan"
            ]
        )
    );
    assert_eq!(
        ok(u, &["path", "get", "agents/t/work", "plan/current"])["node"]["id"],
        theorem.as_str()
    );
    ok(
        u,
        &["path", "set", "agents/t/work", "plan/current", "--delete"],
    );
    assert_eq!(
        ok(u, &["path", "get", "agents/t/work", "plan/current"])["node"],
        Value::Null
    );
    ok(u, &["path", "set", "agents/t/work", "plan/current", &lemma]);

    // ---- log / diff / why --------------------------------------------------------------
    snapshot!("log", ok(u, &["log", "agents/t/work", "-n", "2"]));
    assert_eq!(
        ok(u, &["log"])["commits"].as_array().unwrap().len(),
        1,
        "main has only the root commit"
    );
    snapshot!("diff", ok(u, &["diff", "agents/t/other", "agents/t/work"]));
    snapshot!("why", ok(u, &["why", &theorem, "--depth", "3"]));

    // ---- claim / release ---------------------------------------------------------------
    snapshot!(
        "claim",
        ok(u, &["claim", "subgoal/lemma-42", "--ttl", "120"])
    );
    assert_eq!(
        fails(u, "someone-else", &["claim", "subgoal/lemma-42"]),
        (3, "LEASE_HELD".to_owned())
    );
    assert_eq!(ok(u, &["release", "subgoal/lemma-42"])["released"], true);
    assert_eq!(ok(u, &["release", "subgoal/lemma-42"])["released"], false);

    // ---- merge: directly, and through the queue ------------------------------------------
    snapshot!(
        "merge_run",
        ok(
            u,
            &["merge", "run", "agents/t/work", "--into", "agents/t/other"]
        )
    );
    assert_eq!(
        ok(
            u,
            &["merge", "run", "agents/t/work", "--into", "agents/t/other"]
        )["outcome"],
        "already_merged"
    );
    let request = ok(u, &["merge", "request", "agents/t/work"]);
    snapshot!("merge_request", request);
    let request_id = request["request_id"].to_string();
    assert_eq!(ok(u, &["merge", "status", &request_id])["status"], "queued");
    assert_eq!(ok(u, &["merge-worker", "--once"])["processed"], 1);
    snapshot!(
        "merge_status_done",
        ok(u, &["merge", "status", &request_id])
    );
    assert_eq!(
        ok(u, &["nodes", "main"])["items"].as_array().unwrap().len(),
        7
    );

    // ---- conflicts: main and a second branch disagree about plan/current ------------------
    ok(
        u,
        &[
            "branch",
            "create",
            "agents/t/rival",
            "--from",
            "agents/t/other",
        ],
    );
    ok(
        u,
        &["path", "set", "agents/t/rival", "plan/current", &theorem],
    );
    ok(
        u,
        &["branch", "create", "agents/t/mainline", "--from", "main"],
    );
    ok(
        u,
        &[
            "path",
            "set",
            "agents/t/mainline",
            "plan/current",
            &tool_call,
        ],
    );
    ok(u, &["merge", "request", "agents/t/mainline"]);
    ok(u, &["merge", "request", "agents/t/rival"]);
    assert_eq!(ok(u, &["merge-worker", "--once"])["processed"], 2);
    let open = ok(u, &["conflicts"]);
    snapshot!("conflicts", open);
    let conflict_id = open["items"][0]["id"].to_string();
    snapshot!("resolve", ok(u, &["resolve", &conflict_id, &theorem]));
    assert_eq!(ok(u, &["conflicts"])["items"].as_array().unwrap().len(), 0);
    assert_eq!(
        ok(u, &["conflicts", "--status", "resolved"])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ok(u, &["path", "get", "main", "plan/current"])["node"]["id"],
        theorem.as_str()
    );

    // ---- admin: protect, delete, collect --------------------------------------------------
    snapshot!(
        "branch_protect",
        ok(u, &["branch", "protect", "agents/t/other"])
    );
    assert_eq!(
        fails(u, "tester", &["put", "agents/t/other", "--kind", "x"]),
        (5, "REF_PROTECTED".to_owned())
    );
    snapshot!(
        "branch_delete",
        ok(u, &["branch", "delete", "agents/t/rival"])
    );
    let plan = ok(u, &["gc", "--dry-run"]);
    assert_eq!(
        (plan["dry_run"].clone(), plan["objects"].clone()),
        (Value::Bool(true), serde_json::json!(0)),
        "everything is young"
    );
    snapshot!("gc", ok(u, &["gc"]));

    // ---- stats / schema / version ----------------------------------------------------------
    let stats = ok(u, &["stats"]);
    assert!(
        stats["dedup_ratio"].as_f64().unwrap() > 0.0 && stats["nodes"] == 7,
        "{stats}"
    );
    assert!(
        ok(u, &["schema"])["text"]
            .as_str()
            .unwrap()
            .contains("jennydb.nodes_at(ref)")
    );
    snapshot!("version", ok(u, &["version"]));

    // Text mode is for people: ids are short, one line per item.
    let (code, out) = text(u, &["log", "agents/t/work", "-n", "1"]);
    let line = String::from_utf8(out).unwrap();
    assert_eq!(code, 0);
    assert!(
        line.ends_with("tester           \n") || line.contains("tester"),
        "{line}"
    );
    assert_eq!(
        line.split_whitespace().next().unwrap().len(),
        12,
        "a short id: {line}"
    );

    std::fs::remove_dir_all(&dir).ok();
    db.drop().await;
}

#[tokio::test]
async fn exit_codes_follow_the_spec() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let url = db.conn_string(None);
    let u = url.as_str();

    // 6: not initialized.
    assert_eq!(
        fails(u, "tester", &["put", "main", "--kind", "x"]),
        (6, "NOT_INITIALIZED".to_owned())
    );
    assert_eq!(
        fails(u, "tester", &["stats"]),
        (6, "NOT_INITIALIZED".to_owned())
    );
    ok(u, &["init"]);
    ok(u, &["branch", "create", "work"]);
    let node =
        id_of(&ok(u, &["put", "work", "--kind", "note", "--text", "hello"])["nodes"][0]["id"]);

    // 2: bad arguments.
    for args in [
        &["branch", "create", "bad name"][..],
        &["branch", "create", "deadbeef"],
        &["get", "zz"],
        &["put", "work", "--kind", "Bad Kind"],
        &["put", "work", "--kind", "x", "--attr", "novalue"],
        &["nodes", "work", "--where", "[1]"],
        &["nodes", "work", "--cursor", "nonsense"],
        &["merge", "status", "424242"],
        &["conflicts", "--status", "maybe"],
        &["path", "set", "work", "/bad", &node],
        &["path", "set", "work", "p"],
        &["claim", "k", "--ttl", "0"],
        &["import", "work", "/nonexistent/file.jsonl"],
        &["--config", "/nonexistent/jennydb.toml", "stats"],
    ] {
        let (code, error) = fails(u, "tester", args);
        assert_eq!(code, 2, "{args:?} gave {error}");
        assert!(
            ["INVALID_ARGUMENT", "INVALID_PATH", "INVALID_ATTRS"].contains(&error.as_str()),
            "{args:?} gave {error}"
        );
    }
    // An ambiguous id prefix is also a usage problem (2), and lists the candidates.
    let twin = format!("{}{}", &node[..10], "0".repeat(54));
    db.admin_sql(&format!(
        "BEGIN; INSERT INTO jennydb.objects (id, kind, codec, raw_size, data) VALUES ('\\x{twin}', 3, 0, 1, '\\x00');
         INSERT INTO jennydb.nodes (id, kind) VALUES ('\\x{twin}', 'x'); COMMIT;"
    ))
    .await;
    let (code, value, _) = run(u, "tester", &["get", &node[..10]], None);
    assert_eq!(
        (code, value["error"]["code"].as_str()),
        (2, Some("AMBIGUOUS_ID"))
    );
    assert!(
        value["error"]["hint"].as_str().unwrap().contains(&node),
        "{value}"
    );

    // 4: not found.
    for (args, expected) in [
        (&["put", "nope", "--kind", "x"][..], "REF_NOT_FOUND"),
        (&["log", "nope"], "REF_NOT_FOUND"),
        (&["nodes", "nope"], "REF_NOT_FOUND"),
        (&["branch", "delete", "nope"], "REF_NOT_FOUND"),
        (&["merge", "request", "nope"], "REF_NOT_FOUND"),
        (&["get", "0123456789abcdef"], "NODE_NOT_FOUND"),
        (&["cat", "0123456789abcdef"], "NODE_NOT_FOUND"),
        (&["why", "0123456789abcdef"], "NODE_NOT_FOUND"),
        (&["log", "0123456789abcdef"], "COMMIT_NOT_FOUND"),
        (
            &["put", "work", "--kind", "x", "--from", "0123456789abcdef"],
            "NODE_NOT_FOUND",
        ),
    ] {
        assert_eq!(
            fails(u, "tester", args),
            (4, expected.to_owned()),
            "{args:?}"
        );
    }

    // 5: permissions. Nobody writes main directly; agents stay in their own branches.
    assert_eq!(
        fails(u, "tester", &["put", "main", "--kind", "x"]),
        (5, "REF_PROTECTED".to_owned())
    );
    assert_eq!(
        fails(u, "tester", &["branch", "delete", "main"]),
        (5, "REF_PROTECTED".to_owned())
    );
    let agent = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let agent_url = db.conn_string(Some(&agent));
    let a = agent_url.as_str();
    for (args, expected) in [
        (&["put", "work", "--kind", "x"][..], "PERMISSION_DENIED"),
        (&["branch", "delete", "work"], "PERMISSION_DENIED"),
        (&["branch", "protect", "work"], "PERMISSION_DENIED"),
        (&["merge", "run", "work", "--into", "main"], "REF_PROTECTED"),
        (&["gc"], "PERMISSION_DENIED"),
        (&["merge-worker", "--once"], "PERMISSION_DENIED"),
        (&["init"], "PERMISSION_DENIED"),
    ] {
        assert_eq!(
            fails(a, "agent", args),
            (5, expected.to_owned()),
            "{args:?}"
        );
    }

    // 3: concurrency. A name that is taken, a lease that is held, a path that changed.
    assert_eq!(
        fails(a, "agent", &["branch", "create", "work"]),
        (3, "REF_EXISTS".to_owned())
    );
    ok(u, &["claim", "task"]);
    assert_eq!(
        fails(a, "agent", &["claim", "task"]),
        (3, "LEASE_HELD".to_owned())
    );

    // 1: a gate rejects. From the config file for `merge run`, and recorded on the request
    // for the queue.
    let dir = std::env::temp_dir().join(format!("jennydb-cli-test-{}", db.name));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("jennydb.toml");
    std::fs::write(
        &config,
        "[[merge.gates]]\ntarget = \"gated\"\ncommand = \"sh -c 'exit 1'\"\n",
    )
    .unwrap();
    ok(u, &["branch", "create", "gated"]);
    let config_path = config.to_str().unwrap();
    assert_eq!(
        fails(
            u,
            "tester",
            &[
                "--config",
                config_path,
                "merge",
                "run",
                "work",
                "--into",
                "gated"
            ]
        ),
        (1, "GATE_REJECTED".to_owned())
    );
    // The gate is for another target: the same merge into a different branch goes through.
    ok(u, &["branch", "create", "open"]);
    ok(
        u,
        &[
            "--config",
            config_path,
            "merge",
            "run",
            "work",
            "--into",
            "open",
        ],
    );
    let request = ok(u, &["merge", "request", "work"])["request_id"].to_string();
    ok(u, &["merge-worker", "--once", "--gate", "sh -c 'exit 1'"]);
    let status = ok(u, &["merge", "status", &request]);
    assert_eq!(
        (status["status"].as_str(), status["error"]["code"].as_str()),
        (Some("failed"), Some("GATE_REJECTED"))
    );
    // A config file with a typo is refused, not half-used.
    std::fs::write(&config, "[merge]\ndefualt_policy = \"lww\"\n").unwrap();
    assert_eq!(
        fails(u, "tester", &["--config", config_path, "stats"]),
        (2, "INVALID_ARGUMENT".to_owned())
    );

    std::fs::remove_dir_all(&dir).ok();
    db.drop().await;
}

/// Numbers that a double cannot hold, such as 64-bit ids, are common in agent
/// trajectories. Content keeps them digit for digit; attrs, which the database indexes
/// as JSON, refuse them instead of rounding them.
#[tokio::test]
async fn numbers_are_stored_exactly_or_refused() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let url = db.conn_string(None);
    let u = url.as_str();
    let dir = std::env::temp_dir().join(format!("jennydb-cli-test-{}", db.name));
    std::fs::create_dir_all(&dir).unwrap();
    ok(u, &["init"]);
    ok(u, &["branch", "create", "work"]);

    let exact = r#"{"kind": "event", "content": {"id": 1234567890123456789012, "pi": 3.14159265358979323846, "n": 1.50}}"#;
    let path = dir.join("exact.jsonl");
    std::fs::write(&path, exact).unwrap();
    let imported = ok(u, &["import", "work", path.to_str().unwrap()]);
    let node = id_of(&imported["nodes"][0]["id"]);
    let (code, stored) = text(u, &["cat", &node]);
    assert_eq!(code, 0);
    assert_eq!(
        String::from_utf8(stored).unwrap(),
        r#"{"id": 1234567890123456789012, "pi": 3.14159265358979323846, "n": 1.50}"#,
        "as written, not rounded"
    );

    let inexact_attrs = r#"{"kind": "event", "attrs": {"id": 1234567890123456789012}}"#;
    std::fs::write(&path, inexact_attrs).unwrap();
    assert_eq!(
        fails(u, "tester", &["import", "work", path.to_str().unwrap()]),
        (2, "INVALID_ATTRS".to_owned())
    );
    assert_eq!(
        fails(
            u,
            "tester",
            &[
                "put",
                "work",
                "--kind",
                "event",
                "--attr",
                "id=1234567890123456789012"
            ]
        ),
        (2, "INVALID_ATTRS".to_owned())
    );
    // As a string it is fine, and so is a number a double holds.
    ok(
        u,
        &[
            "put",
            "work",
            "--kind",
            "event",
            "--attr",
            r#"id="1234567890123456789012""#,
            "--attr",
            "n=42",
        ],
    );
    std::fs::remove_dir_all(&dir).ok();
    db.drop().await;
}

/// Issue log #1, #2, #7, #9, #10, #11, #13: small things that new users trip over.
#[tokio::test]
async fn small_conveniences() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let url = db.conn_string(None);
    let u = url.as_str();

    // `--version` and `-V`, as every tool answers them.
    for flag in ["--version", "-V"] {
        assert_eq!(ok(u, &[flag])["format_version"], 1, "{flag}");
        let (code, out) = text(u, &[flag]);
        assert_eq!(code, 0);
        assert!(
            String::from_utf8_lossy(&out).starts_with("jennydb "),
            "{flag}"
        );
    }

    // After the first init: how to give agents and the merge worker logins of their own.
    let (code, out) = text(u, &["init"]);
    assert_eq!(code, 0);
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.contains("IN ROLE jennydb_agent") && out.contains("merge-worker"),
        "{out}"
    );

    // `status`, as jennydb_status shows it, with who holds what.
    ok(u, &["claim", "paper/K7"]);
    let status = ok(u, &["status"]);
    assert_eq!(status["claims_total"], 1);
    assert_eq!(status["claims"][0]["holder"], "tester");
    assert_eq!(status["agent"], "tester");
    assert_eq!(status["counts"]["branches"], 1);
    assert!(status["main_head"].as_str().unwrap().len() == 64);

    // `put --path` names the node in the same commit; --derived-from is --from.
    ok(u, &["branch", "create", "w"]);
    let source = ok(u, &["put", "w", "--kind", "source", "--text", "s"]);
    let source = id_of(&source["nodes"][0]["id"]);
    let put = ok(
        u,
        &[
            "put",
            "w",
            "--kind",
            "status",
            "--text",
            "C5 done",
            "--path",
            "chunni/C5/status",
            "--derived-from",
            &source,
        ],
    );
    let node = id_of(&put["nodes"][0]["id"]);
    let log = ok(u, &["log", "w"]);
    assert_eq!(
        log["commits"].as_array().unwrap().len(),
        3,
        "one commit for put and path"
    );
    let listed = ok(u, &["nodes", "w", "--path-prefix", "chunni/"]);
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["items"][0]["id"], node.as_str());
    assert_eq!(listed["items"][0]["derived_from"][0], source.as_str());

    // `put --help` explains its arguments.
    let (_, help) = text(u, &["put", "--help"]);
    let help = String::from_utf8_lossy(&help);
    for words in [
        "What kind of fact",
        "The media type",
        "one-line description",
        "branch to commit to",
        "--derived-from",
    ] {
        assert!(help.contains(words), "{words}: {help}");
    }

    // `stats` says what its ratio means.
    let (_, stats) = text(u, &["stats"]);
    assert!(String::from_utf8_lossy(&stats).contains("produced/stored"));
    db.drop().await;
}

/// SPEC A.15: `jennydb link` and `jennydb impact`.
#[tokio::test]
async fn links_and_impact() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let url = db.conn_string(None);
    let u = url.as_str();
    ok(u, &["init"]);
    ok(u, &["branch", "create", "work"]);
    let fact =
        id_of(&ok(u, &["put", "work", "--kind", "fact", "--text", "f(0) = 1"])["nodes"][0]["id"]);
    let lemma = id_of(
        &ok(
            u,
            &[
                "put",
                "work",
                "--kind",
                "lemma",
                "--text",
                "f is never 0",
                "--from",
                &fact,
            ],
        )["nodes"][0]["id"],
    );
    let counter =
        id_of(&ok(u, &["put", "work", "--kind", "fact", "--text", "f(2) = 0"])["nodes"][0]["id"]);
    let linked = ok(
        u,
        &[
            "link",
            "work",
            &counter[..10],
            &lemma[..10],
            "--relation",
            "contradicts",
            "--note",
            "f(2) = 0",
        ],
    );
    assert_eq!(linked["link"]["relation"], "contradicts");
    assert_eq!(linked["link"]["to"], serde_json::json!(lemma));
    let link = id_of(&linked["link"]["id"]);

    let impact = ok(u, &["impact", &fact, "--ref", "work"]);
    assert_eq!(impact["total"], 2, "the lemma, and the link to it");
    assert_eq!(impact["dependents"][0]["id"], serde_json::json!(lemma));
    assert_eq!(impact["dependents"][0]["written_by"][0]["agent"], "tester");
    assert_eq!(impact["links"][0]["id"], serde_json::json!(link));
    assert_eq!(impact["links"][0]["depth"], 2);
    assert_eq!(impact["links"][0]["on_ref"], true);
    assert_eq!(
        ok(u, &["impact", &fact])["links"][0]["on_ref"],
        false,
        "main has none of it"
    );
    assert_eq!(ok(u, &["impact", &fact, "--depth", "1"])["total"], 1);

    let (code, out) = text(u, &["impact", &lemma, "--ref", "work"]);
    assert_eq!(code, 0);
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains(&format!(
            "link {} contradicts {}",
            &counter[..12],
            &lemma[..12]
        )),
        "{out}"
    );
    assert!(out.contains("by tester"), "{out}");
    let (_, out) = text(u, &["impact", &link, "--ref", "work"]);
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("Nothing is derived")
    );

    assert_eq!(
        fails(
            u,
            "tester",
            &["link", "work", &fact, &fact, "--relation", "supports"]
        ),
        (2, "INVALID_ARGUMENT".to_owned())
    );
    assert_eq!(
        fails(
            u,
            "tester",
            &["link", "work", &fact, &lemma, "--relation", "Bad Word"]
        ),
        (2, "INVALID_ARGUMENT".to_owned())
    );
    assert_eq!(
        fails(u, "tester", &["impact", "0123456789abcdef"]),
        (4, "NODE_NOT_FOUND".to_owned())
    );
}

/// SPEC A.16: `jennydb access`, and what agents see of it.
#[tokio::test]
async fn access_rules_and_principals() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    let owner_url = db.conn_string(None);
    let o = owner_url.as_str();
    ok(o, &["init"]);
    let team = db.create_login_role("jdb_team", "").await;
    let agent = db
        .create_login_role("jdb_lit", &format!("IN ROLE jennydb_agent, {team}"))
        .await;
    let agent_url = db.conn_string(Some(&agent));
    let a = agent_url.as_str();

    let listed = ok(o, &["access", "list"]);
    assert_eq!(listed["rules"], serde_json::json!([]));
    let (_, out) = text(o, &["access", "list"]);
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("none: every agent may")
    );
    assert_eq!(ok(a, &["status"])["access"]["branch"], Value::Null);

    let rule = ok(
        o,
        &[
            "access",
            "grant",
            &team,
            "branch",
            "teams/a/*",
            "--note",
            "team A",
        ],
    );
    assert_eq!(rule["pattern"], "teams/a/*");
    assert_eq!(rule["note"], "team A");
    ok(o, &["access", "grant", "public", "branch", "runs/*"]);
    let id = rule["id"].as_i64().unwrap().to_string();

    let check = |name: &str| ok(o, &["access", "check", &agent, "branch", name])["allowed"].clone();
    assert_eq!(check("teams/a/x"), true);
    assert_eq!(check("teams/b/x"), false);
    let (_, out) = text(o, &["access", "check", &agent, "branch", "teams/b/x"]);
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("may not branch teams/b/x")
    );

    ok(a, &["branch", "create", "teams/a/lemma"]);
    assert_eq!(
        fails(a, "lit", &["branch", "create", "teams/b/lemma"]).1,
        "PERMISSION_DENIED"
    );
    let status = ok(a, &["status"]);
    assert_eq!(
        status["access"]["branch"],
        serde_json::json!(["runs/*", "teams/a/*"])
    );
    assert_eq!(
        status["access"]["merge"],
        Value::Null,
        "merges are not limited"
    );
    // Agents cannot make rules.
    assert_eq!(
        fails(a, "lit", &["access", "grant", &agent, "branch", "*"]).1,
        "PERMISSION_DENIED"
    );
    assert_eq!(
        fails(
            o,
            "admin",
            &["access", "grant", "no_such_role_x", "branch", "*"]
        )
        .1,
        "INVALID_ARGUMENT"
    );

    // Who the agent's role is, shown with what it wrote.
    let described = ok(
        o,
        &[
            "access",
            "describe",
            &agent,
            "--name",
            "Literature agent",
            "--kind",
            "agent",
            "--responsible",
            &team,
        ],
    );
    assert_eq!(described["name"], "Literature agent");
    let node = ok(
        a,
        &[
            "put",
            "teams/a/lemma",
            "--kind",
            "note",
            "--text",
            "found it",
        ],
    )["nodes"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let why = ok(o, &["why", &node]);
    assert_eq!(
        why["tree"][0]["attestations"][0]["db_user_is"],
        serde_json::json!({ "name": "Literature agent", "kind": "agent", "responsible": team })
    );

    let revoked = ok(o, &["access", "revoke", &id]);
    assert!(revoked["revoked_by"].is_string());
    assert_eq!(
        ok(o, &["access", "list"])["rules"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ok(o, &["access", "list", "--all"])["rules"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        fails(o, "admin", &["access", "revoke", &id]).1,
        "INVALID_ARGUMENT"
    );
    assert_eq!(ok(o, &["access", "forget", &agent])["removed"], true);
    assert_eq!(ok(o, &["access", "forget", &agent])["removed"], false);
}

/// SPEC A.17: JENNYDB_PASSWORD_COMMAND supplies the password, as company sign-in tokens
/// need, and a command that fails says so without showing what it printed.
#[cfg(unix)]
#[tokio::test]
async fn passwords_from_a_command() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    ok(db.conn_string(None).as_str(), &["init"]);
    let role = db
        .create_login_role("jdb_token", "IN ROLE jennydb_agent")
        .await;
    // The role's password is its name. Leave it out of the connection string.
    let url: String = db
        .conn_string(Some(&role))
        .split(' ')
        .filter(|part| !part.starts_with("password="))
        .collect::<Vec<_>>()
        .join(" ");
    let marker = std::env::temp_dir().join(format!("jennydb-token-{role}"));
    let _ = std::fs::remove_file(&marker);
    let with_command = |command: String| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_jennydb"));
        for (name, _) in std::env::vars() {
            if name.starts_with("JENNYDB_") {
                c.env_remove(name);
            }
        }
        c.env("JENNYDB_URL", &url)
            .env("JENNYDB_PASSWORD_COMMAND", command)
            .args(["--json", "status"])
            .output()
            .unwrap()
    };
    let out = with_command(format!("touch '{}'; printf %s {role}", marker.display()));
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["data"]["db_user"], role.as_str());
    assert!(marker.exists(), "the command ran");
    std::fs::remove_file(&marker).unwrap();

    let out = with_command("echo SECRET-TOKEN; echo 'token expired' >&2; exit 1".to_owned());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["error"]["code"], "CONNECTION_FAILED");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("token expired")
    );
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!all.contains("SECRET-TOKEN"), "{all}");
}
