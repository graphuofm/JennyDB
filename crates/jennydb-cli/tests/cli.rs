//! Command line integration tests: every command runs as a real process against a real
//! Postgres, and is checked for its output, its JSON envelope and its exit code.

use std::process::{Command, Output};

use jennydb_store::testing::TestDb;
use serde_json::Value;

const ROOT_ID: &str = "a90fb768fac0ec2a1ecf21f9a67a0504678655f69af48d6d8255afc8aec24732";

/// Runs `jennydb` with a clean JennyDB environment.
fn jennydb(url: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jennydb"));
    for (name, _) in std::env::vars() {
        if name.starts_with("JENNYDB_") {
            command.env_remove(name);
        }
    }
    if let Some(url) = url {
        command.env("JENNYDB_URL", url);
    }
    command.args(args).output().expect("run jennydb")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// Parses the single JSON envelope a `--json` command prints.
fn envelope(output: &Output) -> Value {
    let text = stdout(output);
    assert_eq!(
        text.trim_end().lines().count(),
        1,
        "exactly one line of JSON: {text}"
    );
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert!(value["ok"].is_boolean());
    value
}

fn check<'a>(data: &'a Value, name: &str) -> &'a Value {
    data["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no check {name} in {data}"))
}

#[test]
fn version_needs_no_database() {
    let out = jennydb(None, &["version"]);
    assert_eq!(out.status.code(), Some(0));
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        stdout(&out),
        format!("jennydb {version}\nformat_version 1\nschema_versions 1-6\n")
    );

    let out = jennydb(None, &["version", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        envelope(&out),
        serde_json::json!({
            "ok": true,
            "data": { "version": version, "format_version": 1, "schema_versions": { "min": 1, "max": 6 } }
        })
    );
}

#[test]
fn usage_errors_exit_with_2() {
    for args in [&["no-such-command"][..], &["init", "--bogus"], &[]] {
        assert_eq!(jennydb(None, args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn help_never_shows_the_connection_string() {
    let url = "postgresql://agent:supersecretpw@db.internal/research";
    for args in [&["--help"][..], &["init", "--help"], &["doctor", "-h"]] {
        let out = jennydb(Some(url), args);
        assert_eq!(out.status.code(), Some(0));
        let shown = stdout(&out) + &stderr(&out);
        assert!(shown.contains("JENNYDB_URL"));
        assert!(!shown.contains("supersecretpw"), "{shown}");
    }
}

#[test]
fn missing_or_unreachable_database_exits_with_6() {
    let out = jennydb(None, &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(6));
    let e = envelope(&out);
    assert_eq!(e["ok"], false);
    assert_eq!(e["error"]["code"], "CONNECTION_FAILED");
    assert_eq!(
        e["error"]["hint"],
        "Check JENNYDB_URL and that the database is reachable."
    );

    let url = "postgresql://agent:supersecretpw@127.0.0.1:1/research?connect_timeout=2";
    for args in [&["init", "--json"][..], &["doctor", "--json"]] {
        let out = jennydb(Some(url), args);
        assert_eq!(out.status.code(), Some(6), "{args:?}");
        assert_eq!(envelope(&out)["error"]["code"], "CONNECTION_FAILED");
        assert!(!stdout(&out).contains("supersecretpw"));
    }

    // Text mode: the error and its hint go to standard error.
    let out = jennydb(Some(url), &["doctor"]);
    assert_eq!(out.status.code(), Some(6));
    assert!(
        stderr(&out).starts_with("error[CONNECTION_FAILED]: "),
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("\n  hint: Check JENNYDB_URL"));
    assert!(!stderr(&out).contains("supersecretpw"));

    // --url on the command line works too.
    let out = jennydb(None, &["--url", url, "doctor", "--json"]);
    assert_eq!(out.status.code(), Some(6));
}

#[tokio::test]
async fn init_and_doctor() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let url = db.conn_string(None);

    // Before init: doctor fails with NOT_INITIALIZED, exit code 6, and says what to run.
    let out = jennydb(Some(&url), &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(6));
    let e = envelope(&out);
    assert_eq!(e["ok"], false);
    assert_eq!(e["error"]["code"], "NOT_INITIALIZED");
    assert_eq!(e["error"]["hint"], "Ask an admin to run `jennydb init`.");
    assert_eq!(check(&e["data"], "schema")["status"], "fail");
    assert_eq!(check(&e["data"], "schema")["fix"], "Run `jennydb init`.");

    // init, twice.
    let out = jennydb(Some(&url), &["init", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert_eq!(
        envelope(&out),
        serde_json::json!({
            "ok": true,
            "data": { "applied": [1, 2, 3, 4, 5, 6], "schema_versions": [1, 2, 3, 4, 5, 6], "root_commit": ROOT_ID, "roles": true }
        })
    );
    let out = jennydb(Some(&url), &["init"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        stdout(&out),
        "Already up to date (schema migrations [1, 2, 3, 4, 5, 6]).\nRoot commit a90fb768fac0, protected branch 'main'.\n"
    );

    // After init: healthy, exit code 0.
    let out = jennydb(Some(&url), &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    let e = envelope(&out);
    assert_eq!(e["ok"], true);
    assert_eq!(e["data"]["healthy"], true);
    for name in [
        "postgres_version",
        "schema",
        "root_commit",
        "main_branch",
        "roles",
        "row_level_security",
        "audit_log",
    ] {
        assert_eq!(check(&e["data"], name)["status"], "ok", "{name}");
        assert_eq!(check(&e["data"], name)["fix"], "");
    }
    let text = stdout(&jennydb(Some(&url), &["doctor"]));
    assert!(text.contains("ok    schema"), "{text}");
    assert!(
        text.trim_end().ends_with("0 failed, 1 warning(s)."),
        "{text}"
    );
    db.drop().await;
}

#[tokio::test]
async fn init_no_roles_warns() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let url = db.conn_string(None);

    let out = jennydb(Some(&url), &["init", "--no-roles"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).starts_with("Applied schema migrations [1, 3, 4, 5, 6].\n"));
    assert!(stdout(&out).contains("warning: roles are not installed"));

    let out = jennydb(Some(&url), &["init", "--no-roles", "--json"]);
    assert_eq!(
        envelope(&out)["data"],
        serde_json::json!({
            "applied": [], "schema_versions": [1, 3, 4, 5, 6], "root_commit": ROOT_ID, "roles": false
        })
    );

    // doctor must warn (SPEC 5.3) but the installation is usable: exit code 0.
    let out = jennydb(Some(&url), &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let e = envelope(&out);
    let roles = check(&e["data"], "roles");
    assert_eq!(roles["status"], "warn");
    assert!(roles["fix"].as_str().unwrap().contains("jennydb init"));
    db.drop().await;
}

#[tokio::test]
async fn init_as_an_agent_is_permission_denied() {
    let Some(mut db) = TestDb::create().await else {
        return;
    };
    assert_eq!(
        jennydb(Some(&db.conn_string(None)), &["init"])
            .status
            .code(),
        Some(0)
    );
    let agent = db
        .create_login_role("jdb_agent", "IN ROLE jennydb_agent")
        .await;
    let url = db.conn_string(Some(&agent));

    let out = jennydb(Some(&url), &["init", "--json"]);
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(envelope(&out)["error"]["code"], "PERMISSION_DENIED");

    // The agent can still run doctor, and is told it is subject to row-level security.
    let out = jennydb(Some(&url), &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert_eq!(check(&envelope(&out)["data"], "privileges")["status"], "ok");
    db.drop().await;
}
