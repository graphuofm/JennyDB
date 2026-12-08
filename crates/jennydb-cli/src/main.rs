//! The `jennydb` command line (SPEC section 8).
//!
//! Implemented so far: `init`, `doctor`, `version`. The other commands arrive in T13.
//!
//! Output: human-readable text by default; with `--json`, one JSON envelope on standard
//! output, the same shape the MCP server uses:
//! `{"ok": true, "data": ...}` or `{"ok": false, "error": {"code", "message", "hint"}}`.
//! The exit code follows SPEC 8.3.

use std::io::Write;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use jennydb_core::{Error, ErrorCode, FORMAT_VERSION};
use jennydb_store::{CheckStatus, InitOptions, SCHEMA_VERSION_MAX, SCHEMA_VERSION_MIN, Store};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "jennydb",
    about = "Versioned, deduplicated agent work in your existing Postgres",
    disable_version_flag = true
)]
struct Cli {
    /// Postgres connection string. Prefer the JENNYDB_URL environment variable:
    /// command-line arguments are visible to other users of this machine.
    // hide_env_values: the URL can hold a password and must not show up in --help.
    #[arg(
        long,
        env = "JENNYDB_URL",
        hide_env_values = true,
        global = true,
        value_name = "URL"
    )]
    url: Option<String>,

    /// Print one JSON envelope instead of text.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create or upgrade the jennydb schema, the root commit and the protected branch `main`.
    Init {
        /// Do not create roles or enable row-level security (no CREATEROLE needed).
        #[arg(long)]
        no_roles: bool,
    },
    /// Check the connection and the installation, and say how to fix what is wrong.
    Doctor,
    /// Print the software version, the object format version and the supported schema versions.
    Version,
}

/// What a command produced: the `data` of the envelope, and the text for people.
struct Output {
    data: Value,
    text: String,
    /// Set by `doctor` when a check failed: the output is still shown, but the command
    /// fails with this error.
    failure: Option<Error>,
}

fn error_json(e: &Error) -> Value {
    json!({ "code": e.code.as_str(), "message": e.message, "hint": e.hint })
}

async fn connect(url: Option<&str>) -> Result<Store, Error> {
    let Some(url) = url.filter(|u| !u.trim().is_empty()) else {
        return Err(Error::new(
            ErrorCode::ConnectionFailed,
            "No database connection string was given.",
            "Check JENNYDB_URL and that the database is reachable.",
        ));
    };
    Store::connect(url).await
}

async fn run(cli: &Cli) -> Result<Output, Error> {
    match &cli.command {
        Command::Version => {
            let version = env!("CARGO_PKG_VERSION");
            Ok(Output {
                data: json!({
                    "version": version,
                    "format_version": FORMAT_VERSION,
                    "schema_versions": { "min": SCHEMA_VERSION_MIN, "max": SCHEMA_VERSION_MAX },
                }),
                text: format!(
                    "jennydb {version}\nformat_version {FORMAT_VERSION}\n\
                     schema_versions {SCHEMA_VERSION_MIN}-{SCHEMA_VERSION_MAX}"
                ),
                failure: None,
            })
        }
        Command::Init { no_roles } => {
            let store = connect(cli.url.as_deref()).await?;
            let report = store
                .init(InitOptions {
                    no_roles: *no_roles,
                })
                .await?;
            let mut text = if report.applied.is_empty() {
                format!(
                    "Already up to date (schema migrations {:?}).",
                    report.schema_versions
                )
            } else {
                format!("Applied schema migrations {:?}.", report.applied)
            };
            text.push_str(&format!(
                "\nRoot commit {}, protected branch 'main'.",
                &report.root_commit[..12]
            ));
            if !report.roles {
                text.push_str(
                    "\nwarning: roles are not installed, so row-level security is off and any \
                     connection can change any branch. Run `jennydb init` without --no-roles \
                     as a user with CREATEROLE to add them.",
                );
            }
            Ok(Output {
                data: json!({
                    "applied": report.applied,
                    "schema_versions": report.schema_versions,
                    "root_commit": report.root_commit,
                    "roles": report.roles,
                }),
                text,
                failure: None,
            })
        }
        Command::Doctor => {
            let store = connect(cli.url.as_deref()).await?;
            let report = store.doctor().await?;
            let mut lines = Vec::new();
            for check in &report.checks {
                lines.push(format!(
                    "{:<5} {:<19} {}",
                    check.status.as_str(),
                    check.name,
                    check.message
                ));
                if check.status != CheckStatus::Ok {
                    lines.push(format!("{:<5} {:<19} fix: {}", "", "", check.fix));
                }
            }
            let failed = report
                .checks
                .iter()
                .filter(|c| c.status == CheckStatus::Fail)
                .count();
            lines.push(format!(
                "{failed} failed, {} warning(s).",
                report.warnings()
            ));
            let checks: Vec<Value> = report
                .checks
                .iter()
                .map(|c| {
                    json!({ "name": c.name, "status": c.status.as_str(), "message": c.message, "fix": c.fix })
                })
                .collect();
            Ok(Output {
                data: json!({ "healthy": report.healthy(), "checks": checks }),
                text: lines.join("\n"),
                failure: report.error,
            })
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Usage errors are reported by clap, which exits with code 2 (SPEC 8.3).
    let cli = Cli::parse();
    let (envelope, text, error) = match run(&cli).await {
        Ok(Output {
            data,
            text,
            failure: None,
        }) => (json!({ "ok": true, "data": data }), text, None),
        // SPEC-GAP: when `doctor` finds a failure the envelope is an error envelope, but
        // it still carries the checks in `data`, because they are the point of the command.
        Ok(Output {
            data,
            text,
            failure: Some(e),
        }) => (
            json!({ "ok": false, "error": error_json(&e), "data": data }),
            text,
            Some(e),
        ),
        Err(e) => (
            json!({ "ok": false, "error": error_json(&e) }),
            String::new(),
            Some(e),
        ),
    };
    // writeln, not println: a closed pipe (`jennydb version | head -0`) must not panic.
    let mut stdout = std::io::stdout().lock();
    if cli.json {
        let _ = writeln!(stdout, "{envelope}");
    } else {
        if !text.is_empty() {
            let _ = writeln!(stdout, "{text}");
        }
        if let Some(e) = &error {
            eprintln!("error[{}]: {}\n  hint: {}", e.code, e.message, e.hint);
        }
    }
    match error {
        None => ExitCode::SUCCESS,
        Some(e) => ExitCode::from(e.code.exit_code() as u8),
    }
}
