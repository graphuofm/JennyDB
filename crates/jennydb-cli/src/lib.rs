//! The `jennydb` command line (SPEC section 8).
//!
//! The command line is stateless: every writing command completes one commit.
//!
//! Output: human-readable text by default; with `--json`, one JSON envelope on standard
//! output, the same shape the MCP server uses:
//! `{"ok": true, "data": ...}` or `{"ok": false, "error": {"code", "message", "hint"}}`.
//! The exit code follows SPEC 8.3.
//!
//! This is a library so that the same command line can be started from two places: the
//! `jennydb` binary (`main.rs`) and the `jennydb` command of the Python package, which
//! calls [`run_cli`] through the extension module.

mod config;
pub(crate) mod hook;
mod mcp;
mod render;

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

use base64::Engine;
use clap::{Args, Parser, Subcommand};
use jennydb_core::{
    Error, ErrorCode, FORMAT_VERSION, NodeInput, ObjectId, PreparedNode, prepare_node,
};
use jennydb_merge::{CommandGate, Gate, GateConfig, Outcome, Policy, Worker, WorkerConfig};
use jennydb_store::{
    CheckStatus, CommitRequest, Identity, InitOptions, NodeFilter, SCHEMA_VERSION_MAX,
    SCHEMA_VERSION_MIN, Store,
};
use serde_json::{Value, json};

use config::Config;

/// The most content `get --full` and `cat` will assemble.
const MAX_READ_BYTES: u64 = 1 << 30;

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

    /// The identity recorded in commits and provenance. Defaults to the database user.
    #[arg(long, env = "JENNYDB_AGENT", global = true)]
    agent: Option<String>,

    /// The model, recorded in provenance.
    #[arg(long, env = "JENNYDB_MODEL", global = true)]
    model: Option<String>,

    /// Print one JSON envelope instead of text.
    #[arg(long, global = true)]
    json: bool,

    /// A jennydb.toml with gates, the merge policy and garbage collection settings.
    #[arg(long, env = "JENNYDB_CONFIG", global = true, value_name = "FILE")]
    config: Option<PathBuf>,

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
    /// Create, list, delete or protect branches.
    #[command(subcommand)]
    Branch(BranchCommand),
    /// Write one node to a branch and commit it.
    Put(PutArgs),
    /// Write many nodes from a JSON Lines file in one commit. Each line is an object
    /// with `kind` and optionally `content`, `content_type`, `attrs`, `derived_from`, `path`.
    Import {
        branch: String,
        file: PathBuf,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Show a node's metadata and a preview of its content.
    Get {
        node: String,
        /// Include the whole content.
        #[arg(long)]
        full: bool,
    },
    /// Write a node's content to standard output, as it is.
    Cat { node: String },
    /// List the nodes visible at a branch, tag or commit, newest first.
    Nodes {
        #[arg(value_name = "REF")]
        reference: String,
        #[arg(long)]
        kind: Option<String>,
        /// A JSON object the attrs must contain, like '{"verified": true}'.
        #[arg(long, value_name = "JSON")]
        r#where: Option<String>,
        /// Only nodes that a path starting with this points at, like chunni/C5/.
        #[arg(long, value_name = "PREFIX")]
        path_prefix: Option<String>,
        /// Leave out replaced versions: nodes a path pointed at before it was written
        /// again.
        #[arg(long)]
        current: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Read or set a named path such as plan/current.
    #[command(subcommand)]
    Path(PathCommand),
    /// Show commit history, newest first.
    Log {
        #[arg(value_name = "REF", default_value = "main")]
        reference: String,
        #[arg(short = 'n', default_value_t = 20)]
        limit: usize,
    },
    /// Show what differs between two branches, tags or commits.
    Diff { a: String, b: String },
    /// Explain where a node came from: what it was derived from, and who produced each.
    Why {
        node: String,
        #[arg(long, default_value_t = 5)]
        depth: u32,
    },
    /// Record how one node relates to another, like `jennydb link work A B --relation
    /// contradicts`: a link node, committed to the branch.
    Link {
        /// The branch to commit to.
        branch: String,
        /// The node the link starts at ("A" in "A contradicts B").
        from: String,
        /// The node the link points to.
        to: String,
        /// supports, contradicts, supersedes, refines, duplicates, cites, or another word.
        #[arg(long)]
        relation: String,
        /// Why, in a sentence or two.
        #[arg(long)]
        note: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// List what depends on a node: everything derived from it and the links to it, with
    /// who wrote each. on_ref says whether REF shows it, and
    /// replaced whether it is only an old version of a path there.
    Impact {
        node: String,
        #[arg(long = "ref", value_name = "REF", default_value = "main")]
        reference: String,
        #[arg(long, default_value_t = 5)]
        depth: u32,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Who may create which branches and merge into which targets, and who each
    /// database role is.
    #[command(subcommand)]
    Access(AccessCommand),
    /// Request, check or run a merge.
    #[command(subcommand)]
    Merge(MergeCommand),
    /// Process the merge queue. Needs the merger role.
    MergeWorker {
        /// A gate command applied to every target, in addition to those in the config file.
        #[arg(long = "gate", value_name = "CMD")]
        gates: Vec<String>,
        /// Process what is queued, then exit.
        #[arg(long)]
        once: bool,
    },
    /// List conflicts recorded by merges.
    Conflicts {
        #[arg(long, default_value = "main")]
        target: String,
        #[arg(long, default_value = "open")]
        status: String,
    },
    /// Settle a conflict by choosing a node for the path, or deleting the path.
    Resolve {
        id: i64,
        node: Option<String>,
        #[arg(long, conflicts_with = "node")]
        delete: bool,
    },
    /// Claim a task key so that others skip it. Claims expire.
    Claim {
        key: String,
        /// Seconds until the claim expires.
        #[arg(long, default_value_t = 600)]
        ttl: u32,
    },
    /// Release a claim you hold.
    Release { key: String },
    /// Remove data that no branch, tag or pending merge reaches. Needs the admin role.
    Gc {
        /// Only report what would be removed.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show deduplication ratio, stored bytes and counts.
    Stats,
    /// Serve the Model Context Protocol on standard input and output, for agents.
    Mcp,
    /// Print the tables and SQL functions, for writing queries by hand.
    Schema,
    /// Print the software version, the object format version and the supported schema versions.
    Version,
    /// Who you are, the head of main and how much is stored: what jennydb_status shows
    /// an agent.
    Status,
    /// Claude Code hooks that record which agent did what, without the agents' help.
    #[command(subcommand)]
    Hook(HookCommand),
}

#[derive(Subcommand)]
enum AccessCommand {
    /// List the access rules and who each database role is.
    List {
        /// Include revoked rules.
        #[arg(long)]
        all: bool,
    },
    /// Let members of a database role create branches (`branch`) or ask for merges into
    /// targets (`merge`) whose names PATTERN covers: '*', a name, or a prefix like
    /// 'teams/a/*'. Once any rule exists for an action, only rules allow it. Admins only.
    Grant {
        /// A database role, often a team's group role; 'public' for everyone.
        role: String,
        #[arg(value_parser = ["branch", "merge"])]
        action: String,
        pattern: String,
        /// Why, kept with the rule.
        #[arg(long)]
        note: Option<String>,
    },
    /// Revoke a rule by its id. The rule is kept in the list, marked revoked. Admins only.
    Revoke { id: i64 },
    /// Whether a role may do an action on a name, under the current rules.
    Check {
        role: String,
        #[arg(value_parser = ["branch", "merge"])]
        action: String,
        name: String,
    },
    /// Say who a database role is; shown wherever the role appears as an author.
    /// Admins only.
    Describe {
        role: String,
        /// A display name, like "Jiacheng Ding" or "Nightly literature agent".
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "person", value_parser = ["person", "agent", "service"])]
        kind: String,
        /// How to reach whoever is behind it.
        #[arg(long)]
        contact: Option<String>,
        /// The role answerable for this one, usually a person's.
        #[arg(long)]
        responsible: Option<String>,
    },
    /// Forget who a role is. Admins only.
    Forget { role: String },
}

#[derive(Subcommand)]
enum HookCommand {
    /// PreToolUse: read the hook input on standard input and fill in the `agent` of a
    /// JennyDB tool call with the caller's id. Prints nothing for any other tool.
    Tag,
    /// PostToolUse, SubagentStop, Stop: keep the tool call or the final report as a fact
    /// on the caller's branch runs/<agent>. Never fails the hook.
    Record,
    /// Print the hooks for .claude/settings.json.
    Settings {
        /// Run the hooks on this host over ssh, like user@server, where JennyDB and the
        /// database are; nothing is then needed on this machine.
        #[arg(long, value_name = "HOST")]
        ssh: Option<String>,
        /// An environment variable for the hook commands, like JENNYDB_AGENT=dagj
        /// (repeatable). Keep passwords out: they would be stored in the settings file.
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
    },
}

#[derive(Subcommand)]
enum BranchCommand {
    /// Create a branch from another branch, a tag or a commit.
    Create {
        name: String,
        #[arg(long, default_value = "main")]
        from: String,
        /// Days until the branch expires and can be garbage collected.
        #[arg(long)]
        ttl_days: Option<u32>,
    },
    /// List branches and tags.
    List {
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Delete one of your branches.
    Delete { name: String },
    /// Make a branch protected: it then changes only by merge. Needs the admin role.
    Protect { name: String },
}

#[derive(Args)]
struct PutArgs {
    /// The branch to commit to (your own; main changes only through merges).
    branch: String,
    /// What kind of fact this is, like claim, result, plan, note or paper_status.
    /// Lowercase letters, digits, '.', '_' and '-'.
    #[arg(long)]
    kind: String,
    /// Read the content from this file.
    #[arg(long, conflicts_with_all = ["text", "stdin"])]
    file: Option<PathBuf>,
    /// Use this text as the content.
    #[arg(long, conflicts_with = "stdin")]
    text: Option<String>,
    /// `-` reads the content from standard input.
    #[arg(value_name = "-", value_parser = ["-"])]
    stdin: Option<String>,
    /// The media type of the content, like text/markdown or application/json. Defaults
    /// to text/plain for --text.
    #[arg(long)]
    content_type: Option<String>,
    /// Name the node with this path in the same commit, like plan/current. Writing the
    /// same path again replaces what it points to.
    #[arg(long, value_name = "PATH")]
    path: Option<String>,
    /// An attribute, as key=value. The value is JSON if it parses as JSON, else a string.
    #[arg(long = "attr", value_name = "KEY=VALUE")]
    attrs: Vec<String>,
    /// A node this one was derived from (repeatable). Also --derived-from, the name
    /// the MCP tools and import files use.
    #[arg(long = "from", visible_alias = "derived-from", value_name = "NODE")]
    from: Vec<String>,
    /// A one-line description of the commit.
    #[arg(short, long)]
    message: Option<String>,
}

#[derive(Subcommand)]
enum PathCommand {
    /// Show the node a path points at.
    Get {
        #[arg(value_name = "REF")]
        reference: String,
        path: String,
    },
    /// Point a path at a node, or delete it, and commit.
    Set {
        branch: String,
        path: String,
        node: Option<String>,
        #[arg(long, conflicts_with = "node")]
        delete: bool,
        #[arg(short, long)]
        message: Option<String>,
    },
}

#[derive(Subcommand)]
enum MergeCommand {
    /// Ask for a branch to be merged; the merge worker does it.
    Request {
        source: String,
        #[arg(long, default_value = "main")]
        into: String,
        /// A JSON file with a merge policy (used for targets that are not protected).
        #[arg(long, value_name = "FILE")]
        policy: Option<PathBuf>,
    },
    /// Show the state of a merge request.
    Status { id: i64 },
    /// Merge now. For your own branches, or with the merger role.
    Run {
        source: String,
        #[arg(long)]
        into: String,
    },
}

/// What a command produced.
#[derive(Default)]
struct Output {
    /// The `data` of the envelope.
    data: Value,
    /// The text for people.
    text: String,
    /// Raw bytes for standard output instead of `text` (`cat`).
    raw: Option<Vec<u8>>,
    /// Set by `doctor` when a check failed: the output is still shown, but the command
    /// fails with this error.
    failure: Option<Error>,
}

impl Output {
    fn new(data: Value, text: impl Into<String>) -> Output {
        Output {
            data,
            text: text.into(),
            ..Output::default()
        }
    }
}

fn error_json(e: &Error) -> Value {
    json!({ "code": e.code.as_str(), "message": e.message, "hint": e.hint })
}

fn bad_input(field: &str, reason: impl std::fmt::Display) -> Error {
    Error::invalid_argument(field, reason)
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

/// A connection to an initialized database, and who is writing.
struct Session {
    store: Store,
    who: Identity,
    config: Config,
}

impl Session {
    async fn open(cli: &Cli) -> Result<Session, Error> {
        let config = Config::load(cli.config.as_deref())?;
        let store = connect(cli.url.as_deref()).await?;
        store.ensure_ready().await?;
        // SPEC-GAP: the spec's default agent name is random. A command line that forgets
        // who it was between two commands could not release its own claims, so the
        // default here is the database user.
        let agent = match &cli.agent {
            Some(a) if !a.trim().is_empty() => a.clone(),
            _ => store.whoami().await?,
        };
        let session = std::env::var("JENNYDB_SESSION")
            .ok()
            .filter(|s| !s.is_empty());
        Ok(Session {
            store,
            who: Identity {
                agent,
                model: cli.model.clone(),
                session,
            },
            config,
        })
    }

    /// The gates that apply to merges into `target`.
    fn gates_for(&self, target: &str) -> Result<Vec<CommandGate>, Error> {
        Ok(self
            .config
            .gates()?
            .into_iter()
            .filter(|g| g.target.as_deref().is_none_or(|t| t == target))
            .map(|g| g.gate)
            .collect())
    }
}

fn short(id: &ObjectId) -> String {
    id.short()
}

/// The content and content type of one imported line or one fact of `jennydb_put`.
///
/// `raw` is the JSON text of `value` as it was written, when the caller has it. JSON
/// content is then stored from that text, digit for digit: going through a parsed
/// value would round numbers that a double cannot hold, such as 64-bit ids.
fn import_content(
    value: &Value,
    raw: Option<&str>,
    content_type: Option<&str>,
) -> Result<(Vec<u8>, Option<String>), Error> {
    let explicit = content_type.map(str::to_owned);
    Ok(match value {
        Value::String(s) => (
            s.clone().into_bytes(),
            explicit.or(Some("text/plain".to_owned())),
        ),
        Value::Object(o) if o.len() == 1 && o.get("base64").is_some_and(Value::is_string) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(o["base64"].as_str().unwrap_or_default())
                .map_err(|e| bad_input("content", format_args!("base64 is not valid ({e})")))?;
            (bytes, explicit)
        }
        Value::Object(_) | Value::Array(_) => (
            raw.map_or_else(|| value.to_string(), str::to_owned)
                .into_bytes(),
            explicit.or(Some("application/json".to_owned())),
        ),
        _ => {
            return Err(bad_input(
                "content",
                "must be a string, a JSON object or array, or {\"base64\": \"...\"}",
            ));
        }
    })
}

/// One line of an import file with `content` and `attrs` as their original text.
#[derive(serde::Deserialize)]
struct ExactLine<'a> {
    #[serde(borrow, default)]
    content: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    attrs: Option<&'a serde_json::value::RawValue>,
}

/// Writes prepared nodes and commits them with the given paths; the common tail of
/// `put` and `import`.
async fn write_and_commit(
    s: &Session,
    branch: &str,
    nodes: &[PreparedNode],
    paths: &[(String, Option<ObjectId>)],
    message: Option<&str>,
) -> Result<Output, Error> {
    // Before uploading anything: a commit that cannot succeed should not leave data
    // behind for the garbage collector.
    s.store.check_committable(branch).await?;
    let report = s.store.write_nodes(nodes).await?;
    let adds: Vec<ObjectId> = nodes.iter().map(|n| n.id).collect();
    let commit = s
        .store
        .commit(
            &s.who,
            &CommitRequest {
                branch,
                adds: &adds,
                paths,
                message,
                ..Default::default()
            },
        )
        .await?;
    let shown: Vec<Value> = nodes
        .iter()
        .take(50)
        .map(|n| json!({ "id": n.id.to_hex(), "short_id": n.id.short(), "deduped": !report.new_node_ids.contains(&n.id) }))
        .collect();
    let mut text = format!("commit {}", short(&commit.id));
    for n in nodes.iter().take(50) {
        let note = if report.new_node_ids.contains(&n.id) {
            ""
        } else {
            " (already stored)"
        };
        text.push_str(&format!("\nnode {}{note}", short(&n.id)));
    }
    if nodes.len() > 50 {
        text.push_str(&format!("\n... and {} more nodes", nodes.len() - 50));
    }
    Ok(Output::new(
        json!({ "commit": commit.id.to_hex(), "count": nodes.len(), "nodes": shown, "truncated": nodes.len() > 50 }),
        text,
    ))
}

async fn run(cli: &Cli) -> Result<Output, Error> {
    match &cli.command {
        Command::Version => {
            let version = env!("CARGO_PKG_VERSION");
            Ok(Output::new(
                json!({
                    "version": version,
                    "format_version": FORMAT_VERSION,
                    "schema_versions": { "min": SCHEMA_VERSION_MIN, "max": SCHEMA_VERSION_MAX },
                }),
                format!(
                    "jennydb {version}\nformat_version {FORMAT_VERSION}\n\
                     schema_versions {SCHEMA_VERSION_MIN}-{SCHEMA_VERSION_MAX}"
                ),
            ))
        }
        Command::Mcp => {
            mcp::serve(mcp::Settings {
                url: cli.url.clone(),
                agent: cli.agent.clone(),
                model: cli.model.clone(),
                config: cli.config.clone(),
            })
            .await?;
            // Standard output belongs to the protocol: nothing is printed after it.
            Ok(Output::default())
        }
        Command::Schema => {
            let text = include_str!("schema.txt").trim_end();
            Ok(Output::new(json!({ "text": text }), text))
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
            } else if !report.applied.is_empty() {
                // Once, when the database was just set up: what to do next.
                text.push_str(
                    "\nNext, give each agent (or group of agents) a login of its own, and run \
                     the merge worker as one with the merger role:\n  \
                     CREATE ROLE agent_a17 LOGIN PASSWORD '...' IN ROLE jennydb_agent;\n  \
                     CREATE ROLE jennydb_worker LOGIN PASSWORD '...' IN ROLE jennydb_merger;\n\
                     Then keep `jennydb merge-worker` running (as jennydb_worker): merges into \
                     main wait for it.",
                );
            }
            Ok(Output::new(
                json!({
                    "applied": report.applied,
                    "schema_versions": report.schema_versions,
                    "root_commit": report.root_commit,
                    "roles": report.roles,
                }),
                text,
            ))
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
                .map(|c| json!({ "name": c.name, "status": c.status.as_str(), "message": c.message, "fix": c.fix }))
                .collect();
            Ok(Output {
                data: json!({ "healthy": report.healthy(), "checks": checks }),
                text: lines.join("\n"),
                failure: report.error,
                ..Output::default()
            })
        }
        Command::Branch(cmd) => {
            let s = Session::open(cli).await?;
            match cmd {
                BranchCommand::Create {
                    name,
                    from,
                    ttl_days,
                } => {
                    let ttl = ttl_days.or(s.config.gc.branch_ttl_days).or(Some(7));
                    let (branch, created) = s.store.create_branch(name, from, ttl).await?;
                    let verb = if created { "Created" } else { "Already have" };
                    Ok(Output::new(
                        json!({ "branch": branch.name, "head": branch.commit_id.to_hex(), "created": created }),
                        format!(
                            "{verb} branch {} at {}",
                            branch.name,
                            short(&branch.commit_id)
                        ),
                    ))
                }
                BranchCommand::List {
                    prefix,
                    limit,
                    cursor,
                } => {
                    let page = s
                        .store
                        .list_refs(prefix.as_deref(), *limit, cursor.as_deref())
                        .await?;
                    let mut lines: Vec<String> = page
                        .items
                        .iter()
                        .map(|r| {
                            let flags = if r.protected { " (protected)" } else { "" };
                            format!("{} {} {}{flags}", short(&r.commit_id), r.kind, r.name)
                        })
                        .collect();
                    if let Some(next) = &page.next_cursor {
                        lines.push(format!("more: --cursor {next}"));
                    }
                    Ok(Output::new(
                        json!({
                            "items": page.items.iter().map(render::reference).collect::<Vec<_>>(),
                            "next_cursor": page.next_cursor,
                        }),
                        lines.join("\n"),
                    ))
                }
                BranchCommand::Delete { name } => {
                    s.store.delete_branch(name).await?;
                    Ok(Output::new(
                        json!({ "deleted": name }),
                        format!("Deleted branch {name}"),
                    ))
                }
                BranchCommand::Protect { name } => {
                    let branch = s.store.protect_branch(name).await?;
                    Ok(Output::new(
                        json!({ "branch": branch.name, "protected": branch.protected }),
                        format!("Branch {name} is protected"),
                    ))
                }
            }
        }
        Command::Put(args) => {
            let s = Session::open(cli).await?;
            let (content, default_type): (Option<Vec<u8>>, Option<&str>) =
                if let Some(file) = &args.file {
                    let bytes = tokio::fs::read(file).await.map_err(|e| {
                        bad_input("file", format_args!("cannot read {} ({e})", file.display()))
                    })?;
                    (Some(bytes), None)
                } else if let Some(text) = &args.text {
                    (Some(text.clone().into_bytes()), Some("text/plain"))
                } else if args.stdin.is_some() {
                    use tokio::io::AsyncReadExt;
                    let mut bytes = Vec::new();
                    tokio::io::stdin()
                        .read_to_end(&mut bytes)
                        .await
                        .map_err(|e| {
                            bad_input("-", format_args!("cannot read standard input ({e})"))
                        })?;
                    (Some(bytes), None)
                } else {
                    (None, None)
                };
            let content_type = args.content_type.as_deref().or(default_type);
            let mut attrs = serde_json::Map::new();
            for pair in &args.attrs {
                let Some((key, value)) = pair.split_once('=') else {
                    return Err(bad_input("attr", "must be key=value"));
                };
                // A number that a double cannot hold would be rounded on the way in.
                if jennydb_core::json::parse(value.as_bytes())
                    == Err(jennydb_core::json::JsonError::InexactNumber)
                {
                    return Err(Error::invalid_attrs(format_args!(
                        "the value of '{key}' is a number that cannot be stored exactly"
                    )));
                }
                let value =
                    serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned()));
                attrs.insert(key.to_owned(), value);
            }
            let attrs_text = (!attrs.is_empty()).then(|| Value::Object(attrs).to_string());
            let mut derived = Vec::new();
            for source in &args.from {
                derived.push(s.store.resolve_node(source).await?);
            }
            let node = prepare_node(&NodeInput {
                kind: &args.kind,
                content: content.as_deref(),
                content_type: if content.is_some() {
                    content_type
                } else {
                    args.content_type.as_deref()
                },
                attrs: attrs_text.as_deref(),
                derived_from: &derived,
                ..NodeInput::new(&args.kind)
            })?;
            let paths: Vec<(String, Option<ObjectId>)> = args
                .path
                .iter()
                .map(|p| (p.clone(), Some(node.id)))
                .collect();
            write_and_commit(
                &s,
                &args.branch,
                std::slice::from_ref(&node),
                &paths,
                args.message.as_deref(),
            )
            .await
        }
        Command::Import {
            branch,
            file,
            message,
        } => {
            let s = Session::open(cli).await?;
            let text = tokio::fs::read_to_string(file).await.map_err(|e| {
                bad_input("file", format_args!("cannot read {} ({e})", file.display()))
            })?;
            let mut nodes = Vec::new();
            let mut paths: Vec<(String, Option<ObjectId>)> = Vec::new();
            for (number, line) in text
                .lines()
                .enumerate()
                .filter(|(_, l)| !l.trim().is_empty())
            {
                let at = |reason: String| {
                    bad_input("file", format_args!("line {}: {reason}", number + 1))
                };
                let value: Value =
                    serde_json::from_str(line).map_err(|e| at(format!("not valid JSON ({e})")))?;
                // The same line again, keeping `content` and `attrs` as written.
                let exact: ExactLine =
                    serde_json::from_str(line).map_err(|e| at(format!("not valid JSON ({e})")))?;
                let Some(object) = value.as_object() else {
                    return Err(at("must be a JSON object".to_owned()));
                };
                for key in object.keys() {
                    if ![
                        "kind",
                        "content",
                        "content_type",
                        "attrs",
                        "derived_from",
                        "path",
                    ]
                    .contains(&key.as_str())
                    {
                        return Err(at(format!("unknown field '{key}'")));
                    }
                }
                let kind = object
                    .get("kind")
                    .and_then(Value::as_str)
                    .ok_or_else(|| at("needs a 'kind'".to_owned()))?;
                let declared = object.get("content_type").and_then(Value::as_str);
                let (content, content_type) = match object.get("content") {
                    None | Some(Value::Null) => (None, declared.map(str::to_owned)),
                    Some(value) => {
                        let (bytes, ct) =
                            import_content(value, exact.content.map(|r| r.get()), declared)
                                .map_err(|e| at(e.message))?;
                        (Some(bytes), ct)
                    }
                };
                let attrs = match object.get("attrs") {
                    None | Some(Value::Null) => None,
                    Some(a @ Value::Object(_)) => Some(
                        exact
                            .attrs
                            .map_or_else(|| a.to_string(), |r| r.get().to_owned()),
                    ),
                    Some(_) => return Err(at("'attrs' must be a JSON object".to_owned())),
                };
                let mut derived = Vec::new();
                for source in object
                    .get("derived_from")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let id = source.as_str().ok_or_else(|| {
                        at("'derived_from' must be a list of node ids".to_owned())
                    })?;
                    derived.push(s.store.resolve_node(id).await?);
                }
                let node = prepare_node(&NodeInput {
                    kind,
                    content: content.as_deref(),
                    content_type: content_type.as_deref(),
                    attrs: attrs.as_deref(),
                    derived_from: &derived,
                    ..NodeInput::new(kind)
                })
                .map_err(|e| {
                    Error::new(
                        e.code,
                        format!("line {}: {}", number + 1, e.message),
                        e.hint,
                    )
                })?;
                if let Some(path) = object.get("path").and_then(Value::as_str) {
                    paths.push((path.to_owned(), Some(node.id)));
                }
                nodes.push(node);
            }
            if nodes.is_empty() {
                return Err(bad_input("file", "has no lines to import"));
            }
            write_and_commit(&s, branch, &nodes, &paths, message.as_deref()).await
        }
        Command::Get { node, full } => {
            let s = Session::open(cli).await?;
            let id = s.store.resolve_node(node).await?;
            let info = s.store.node_info(&id).await?;
            let mut data = json!({ "node": render::node(&info) });
            let mut text = format!(
                "node {}\nkind {}\ncontent_type {}\nsize {}\nattrs {}",
                info.id,
                info.kind,
                info.content_type,
                info.size.map_or("-".to_owned(), |n| n.to_string()),
                info.attrs
            );
            for source in &info.derived_from {
                text.push_str(&format!("\nderived_from {source}"));
            }
            if *full {
                let content = s.store.read_node_content(&id, MAX_READ_BYTES).await?;
                data["content"] = content.as_deref().map_or(Value::Null, render::content);
                if let Some(bytes) = &content {
                    text.push_str(&format!("\n\n{}", String::from_utf8_lossy(bytes)));
                }
            } else if let Some(preview) = &info.preview {
                text.push_str(&format!("\n\n{preview}"));
                if info.size.is_some_and(|n| n as usize > preview.len()) {
                    text.push_str("\n... (use --full for everything)");
                }
            }
            Ok(Output::new(data, text))
        }
        Command::Cat { node } => {
            let s = Session::open(cli).await?;
            let id = s.store.resolve_node(node).await?;
            let content = s
                .store
                .read_node_content(&id, MAX_READ_BYTES)
                .await?
                .unwrap_or_default();
            Ok(Output {
                data: json!({ "content": render::content(&content) }),
                raw: Some(content),
                ..Output::default()
            })
        }
        Command::Nodes {
            reference,
            kind,
            r#where,
            path_prefix,
            current,
            limit,
            cursor,
        } => {
            let s = Session::open(cli).await?;
            let filter = NodeFilter {
                kind: kind.as_deref(),
                where_attrs: r#where.as_deref(),
                path_prefix: path_prefix.as_deref(),
                exclude_replaced: *current,
            };
            let listing = s
                .store
                .listing(reference, &filter, *limit, cursor.as_deref())
                .await?;
            let (page, total) = (listing.page, listing.total);
            let mut lines: Vec<String> = page
                .items
                .iter()
                .map(|n| {
                    let preview: String = n
                        .preview
                        .as_deref()
                        .unwrap_or("")
                        .chars()
                        .take(60)
                        .collect();
                    format!(
                        "{} {:<12} {}",
                        short(&n.id),
                        n.kind,
                        preview.replace('\n', " ")
                    )
                })
                .collect();
            if let Some(next) = &page.next_cursor {
                lines.push(format!("{total} in all; more: --cursor {next}"));
            }
            Ok(Output::new(
                json!({
                    "items": page.items.iter().map(render::node).collect::<Vec<_>>(),
                    "next_cursor": page.next_cursor,
                    "total": total,
                }),
                lines.join("\n"),
            ))
        }
        Command::Path(cmd) => {
            let s = Session::open(cli).await?;
            match cmd {
                PathCommand::Get { reference, path } => {
                    let found = s.store.path(reference, path).await?;
                    let info = match &found {
                        Some(id) => Some(s.store.node_info(id).await?),
                        None => None,
                    };
                    let text = match &info {
                        Some(n) => format!("{path} -> {} ({})", short(&n.id), n.kind),
                        None => format!("{path} is not set"),
                    };
                    Ok(Output::new(
                        json!({ "path": path, "node": info.as_ref().map(render::node) }),
                        text,
                    ))
                }
                PathCommand::Set {
                    branch,
                    path,
                    node,
                    delete,
                    message,
                } => {
                    let target = match (node, delete) {
                        (Some(n), false) => Some(s.store.resolve_node(n).await?),
                        (None, true) => None,
                        _ => return Err(bad_input("node", "give a node id, or --delete")),
                    };
                    // The path is changed against the branch as it is now.
                    let head = s.store.get_ref(branch).await?.commit_id;
                    let paths = [(path.clone(), target)];
                    let commit = s
                        .store
                        .commit(
                            &s.who,
                            &CommitRequest {
                                branch,
                                paths: &paths,
                                message: message.as_deref(),
                                expected_head: Some(head),
                                ..Default::default()
                            },
                        )
                        .await?;
                    let what = target.map_or("deleted".to_owned(), |t| format!("-> {}", short(&t)));
                    Ok(Output::new(
                        json!({ "commit": commit.id.to_hex(), "path": path, "node": render::opt_id(target.as_ref()) }),
                        format!("commit {}\n{path} {what}", short(&commit.id)),
                    ))
                }
            }
        }
        Command::Log { reference, limit } => {
            let s = Session::open(cli).await?;
            let commits = s.store.log(reference, *limit).await?;
            let lines: Vec<String> = commits
                .iter()
                .map(|c| {
                    format!(
                        "{} {} {:<16} {}",
                        short(&c.id),
                        render::rfc3339(c.created_at_ms as i64),
                        c.author,
                        c.message.as_deref().unwrap_or("")
                    )
                })
                .collect();
            Ok(Output::new(
                json!({ "commits": commits.iter().map(render::commit).collect::<Vec<_>>() }),
                lines.join("\n"),
            ))
        }
        Command::Diff { a, b } => {
            let s = Session::open(cli).await?;
            let diff = s.store.diff(a, b).await?;
            let mut lines = Vec::new();
            lines.extend(
                diff.only_in_a
                    .iter()
                    .map(|n| format!("- {}  only in {a}", short(n))),
            );
            lines.extend(
                diff.only_in_b
                    .iter()
                    .map(|n| format!("+ {}  only in {b}", short(n))),
            );
            for (path, x, y) in &diff.path_changes {
                let show = |n: &Option<ObjectId>| n.as_ref().map_or("(not set)".to_owned(), short);
                lines.push(format!("~ {path}: {} -> {}", show(x), show(y)));
            }
            if lines.is_empty() {
                lines.push("no differences".to_owned());
            }
            Ok(Output::new(
                json!({
                    "only_in_a": diff.only_in_a.iter().map(render::id).collect::<Vec<_>>(),
                    "only_in_b": diff.only_in_b.iter().map(render::id).collect::<Vec<_>>(),
                    "path_changes": diff.path_changes.iter().map(|(p, x, y)| {
                        json!({ "path": p, "a": render::opt_id(x.as_ref()), "b": render::opt_id(y.as_ref()) })
                    }).collect::<Vec<_>>(),
                }),
                lines.join("\n"),
            ))
        }
        Command::Why { node, depth } => {
            let s = Session::open(cli).await?;
            let id = s.store.resolve_node(node).await?;
            let tree = s.store.derivation(&id, *depth).await?;
            let ids: Vec<ObjectId> = tree.iter().map(|(n, _)| n.id).collect();
            let attestations = s.store.attestations(&ids).await?;
            let runs = hook::run_branches(
                &s.store,
                &attestations
                    .iter()
                    .map(|a| a.agent.clone())
                    .collect::<Vec<_>>(),
            )
            .await;
            let mut lines = Vec::new();
            let mut items = Vec::new();
            for (info, level) in &tree {
                let by: Vec<&jennydb_store::Attestation> = attestations
                    .iter()
                    .filter(|a| a.node_id == info.id)
                    .collect();
                let indent = "  ".repeat(*level as usize);
                let preview: String = info
                    .preview
                    .as_deref()
                    .unwrap_or("")
                    .chars()
                    .take(60)
                    .collect();
                lines.push(format!(
                    "{indent}{} {} {}",
                    short(&info.id),
                    info.kind,
                    preview.replace('\n', " ")
                ));
                for a in &by {
                    let model = a
                        .model
                        .as_deref()
                        .map_or(String::new(), |m| format!(", model {m}"));
                    let run = runs
                        .get(&a.agent)
                        .map_or(String::new(), |r| format!(", run {r}"));
                    lines.push(format!(
                        "{indent}  by {}{model} in commit {}{run}",
                        a.agent,
                        short(&a.commit_id)
                    ));
                }
                items.push(json!({
                    "node": render::node(info),
                    "depth": level,
                    "attestations": by
                        .iter()
                        .map(|a| {
                            let mut value = render::attestation(a);
                            if let Some(run) = runs.get(&a.agent) {
                                value["run"] = json!(run);
                            }
                            value
                        })
                        .collect::<Vec<_>>(),
                }));
            }
            Ok(Output::new(json!({ "tree": items }), lines.join("\n")))
        }
        Command::Link {
            branch,
            from,
            to,
            relation,
            note,
            message,
        } => {
            let s = Session::open(cli).await?;
            jennydb_core::link::check_relation(relation)?;
            let (from, to) = (
                s.store.resolve_node(from).await?,
                s.store.resolve_node(to).await?,
            );
            let node = jennydb_core::prepare_link(from, to, relation, note.as_deref())?;
            let message = message
                .clone()
                .unwrap_or_else(|| format!("{} {relation} {}", from.short(), to.short()));
            let mut out =
                write_and_commit(&s, branch, std::slice::from_ref(&node), &[], Some(&message))
                    .await?;
            out.data["link"] = json!({
                "id": node.id.to_hex(),
                "relation": relation,
                "from": from.to_hex(),
                "to": to.to_hex(),
            });
            Ok(out)
        }
        Command::Impact {
            node,
            reference,
            depth,
            limit,
        } => {
            let s = Session::open(cli).await?;
            let id = s.store.resolve_node(node).await?;
            let impact = s
                .store
                .impact(reference, &id, (*depth).max(1), (*limit).max(1))
                .await?;
            let mut ids: Vec<ObjectId> = impact.items.iter().map(|i| i.info.id).collect();
            ids.push(id);
            let attestations = s.store.attestations(&ids).await?;
            let runs = hook::run_branches(
                &s.store,
                &attestations
                    .iter()
                    .map(|a| a.agent.clone())
                    .collect::<Vec<_>>(),
            )
            .await;
            let authors = |id: &ObjectId| -> String {
                let names: Vec<&str> = attestations
                    .iter()
                    .filter(|a| a.node_id == *id)
                    .map(|a| a.agent.as_str())
                    .collect();
                if names.is_empty() {
                    String::new()
                } else {
                    format!("  by {}", names.join(", "))
                }
            };
            let line = |info: &jennydb_store::NodeInfo| -> String {
                let preview: String = info
                    .preview
                    .as_deref()
                    .unwrap_or("")
                    .chars()
                    .take(60)
                    .collect();
                preview.replace('\n', " ")
            };
            let mut lines = vec![format!(
                "{} {} {}{}",
                short(&impact.node.id),
                impact.node.kind,
                line(&impact.node),
                authors(&impact.node.id)
            )];
            for item in &impact.items {
                let indent = "  ".repeat(item.depth as usize);
                let gone = if item.replaced {
                    format!(" (replaced on {reference})")
                } else if item.on_ref {
                    String::new()
                } else {
                    format!(" (not on {reference})")
                };
                let what = match &item.link {
                    Some(l) => format!("link {} {} {}", short(&l.from), l.relation, short(&l.to)),
                    None => item.info.kind.clone(),
                };
                lines.push(format!(
                    "{indent}{} {what} {}{gone}{}",
                    short(&item.info.id),
                    line(&item.info),
                    authors(&item.info.id)
                ));
            }
            if (impact.items.len() as u64) < impact.total {
                lines.push(format!(
                    "... {} more; raise --limit",
                    impact.total - impact.items.len() as u64
                ));
            }
            if impact.total == 0 {
                lines.push("Nothing is derived from this node or linked to it.".to_owned());
            }
            let data = render::impact(&impact, reference, &attestations, &runs, |p| p.to_owned());
            Ok(Output::new(data, lines.join("\n")))
        }
        Command::Access(cmd) => {
            let s = Session::open(cli).await?;
            let rule_json = |r: &jennydb_store::AccessRule| {
                json!({
                    "id": r.id,
                    "role": r.grantee,
                    "action": r.action,
                    "pattern": r.pattern,
                    "note": r.note,
                    "granted_by": r.granted_by,
                    "granted_at": render::rfc3339(r.granted_at_ms),
                    "revoked_by": r.revoked_by,
                    "revoked_at": r.revoked_at_ms.map(render::rfc3339),
                })
            };
            let rule_line = |r: &jennydb_store::AccessRule| {
                let revoked = r
                    .revoked_by
                    .as_ref()
                    .map_or(String::new(), |by| format!("  (revoked by {by})"));
                format!(
                    "{:>4}  {:<20} {:<6} {}{}",
                    r.id, r.grantee, r.action, r.pattern, revoked
                )
            };
            let principal_json = |p: &jennydb_store::Principal| {
                json!({
                    "role": p.role,
                    "name": p.display_name,
                    "kind": p.kind,
                    "contact": p.contact,
                    "responsible": p.responsible,
                    "updated_by": p.updated_by,
                    "updated_at": render::rfc3339(p.updated_at_ms),
                })
            };
            let principal_line = |p: &jennydb_store::Principal| {
                let responsible = p
                    .responsible
                    .as_ref()
                    .map_or(String::new(), |r| format!(", answerable: {r}"));
                format!(
                    "{:<20} {} ({}{responsible})",
                    p.role, p.display_name, p.kind
                )
            };
            match cmd {
                AccessCommand::List { all } => {
                    let rules = s.store.access_rules(*all).await?;
                    let principals = s.store.principals().await?;
                    let mut text = String::from("Access rules:");
                    if rules.is_empty() {
                        text.push_str(
                            "\n  none: every agent may create any branch and ask for any merge",
                        );
                    }
                    for r in &rules {
                        text.push_str(&format!("\n  {}", rule_line(r)));
                    }
                    for action in jennydb_store::access::ACTIONS {
                        let limited = rules
                            .iter()
                            .any(|r| r.action == action && r.revoked_at_ms.is_none());
                        if !rules.is_empty() && !limited {
                            text.push_str(&format!("\n  ({action}: no rule, so not limited)"));
                        }
                    }
                    text.push_str("\nPrincipals:");
                    if principals.is_empty() {
                        text.push_str("\n  none (jennydb access describe ROLE --name ...)");
                    }
                    for p in &principals {
                        text.push_str(&format!("\n  {}", principal_line(p)));
                    }
                    Ok(Output::new(
                        json!({
                            "rules": rules.iter().map(rule_json).collect::<Vec<_>>(),
                            "principals": principals.iter().map(principal_json).collect::<Vec<_>>(),
                        }),
                        text,
                    ))
                }
                AccessCommand::Grant {
                    role,
                    action,
                    pattern,
                    note,
                } => {
                    let rule = s
                        .store
                        .grant_access(role, action, pattern, note.as_deref())
                        .await?;
                    Ok(Output::new(
                        rule_json(&rule),
                        format!("Granted rule {}: {role} may {action} {pattern}", rule.id),
                    ))
                }
                AccessCommand::Revoke { id } => {
                    let rule = s.store.revoke_access(*id).await?;
                    Ok(Output::new(
                        rule_json(&rule),
                        format!("Revoked rule {}: {}", rule.id, rule_line(&rule).trim()),
                    ))
                }
                AccessCommand::Check { role, action, name } => {
                    let allowed = s.store.allowed(role, action, name).await?;
                    Ok(Output::new(
                        json!({ "role": role, "action": action, "name": name, "allowed": allowed }),
                        format!(
                            "{role} {} {action} {name}",
                            if allowed { "may" } else { "may not" }
                        ),
                    ))
                }
                AccessCommand::Describe {
                    role,
                    name,
                    kind,
                    contact,
                    responsible,
                } => {
                    let p = s
                        .store
                        .set_principal(role, name, kind, contact.as_deref(), responsible.as_deref())
                        .await?;
                    Ok(Output::new(principal_json(&p), principal_line(&p)))
                }
                AccessCommand::Forget { role } => {
                    let removed = s.store.remove_principal(role).await?;
                    Ok(Output::new(
                        json!({ "role": role, "removed": removed }),
                        if removed {
                            format!("Forgot who {role} is.")
                        } else {
                            format!("Nothing was recorded about {role}.")
                        },
                    ))
                }
            }
        }
        Command::Merge(cmd) => {
            let s = Session::open(cli).await?;
            match cmd {
                MergeCommand::Request {
                    source,
                    into,
                    policy,
                } => {
                    let policy = match policy {
                        None => None,
                        Some(file) => {
                            let text = std::fs::read_to_string(file).map_err(|e| {
                                bad_input(
                                    "policy",
                                    format_args!("cannot read {} ({e})", file.display()),
                                )
                            })?;
                            Some(Policy::from_json(&text)?)
                        }
                    };
                    let request = jennydb_merge::enqueue(
                        &s.store,
                        source,
                        into,
                        policy.as_ref(),
                        &s.who.agent,
                    )
                    .await?;
                    Ok(Output::new(
                        json!({ "request_id": request.id, "status": request.status }),
                        format!(
                            "merge request {} is {}\ncheck it with: jennydb merge status {}",
                            request.id, request.status, request.id
                        ),
                    ))
                }
                MergeCommand::Status { id } => {
                    let report = jennydb_merge::request_report(&s.store, *id).await?;
                    let r = &report.request;
                    let mut text = format!(
                        "merge request {}: {} into {} is {}",
                        r.id, r.source, r.target, r.status
                    );
                    if let Some(outcome) = report.outcome {
                        text.push_str(&format!(" ({})", outcome.replace('_', " ")));
                    }
                    if let Some(commit) = &r.result_commit {
                        text.push_str(&format!("\nresult commit {}", short(commit)));
                    }
                    if !report.conflicts.is_empty() {
                        text.push_str(&format!(
                            "\n{} conflict(s); {} kept its own version of: {}\nsee them with: jennydb conflicts --target {}",
                            report.conflicts.len(),
                            r.target,
                            report.conflicts.join(", "),
                            r.target
                        ));
                    }
                    if let Some(ahead) = report.ahead {
                        text.push_str(&format!("\n{ahead} request(s) ahead of it"));
                    }
                    if let Some(code) = &r.error_code {
                        text.push_str(&format!(
                            "\n{code}: {}",
                            r.error_detail.as_deref().unwrap_or("")
                        ));
                    }
                    let error = r
                        .error_code
                        .as_ref()
                        .map(|code| json!({ "code": code, "hint": r.error_detail }));
                    Ok(Output::new(
                        json!({
                            "request_id": r.id,
                            "source": r.source,
                            "target": r.target,
                            "status": r.status,
                            "result_commit": render::opt_id(r.result_commit.as_ref()),
                            "error": error,
                            "outcome": report.outcome,
                            "conflicts": report.conflicts,
                            "ahead": report.ahead,
                        }),
                        text,
                    ))
                }
                MergeCommand::Run { source, into } => {
                    let source_commit = s.store.resolve_commit(source).await?;
                    let gates = s.gates_for(into)?;
                    let gate_refs: Vec<&dyn Gate> = gates.iter().map(|g| g as &dyn Gate).collect();
                    let policy = s.config.policy()?;
                    let result = jennydb_merge::merge(
                        &s.store,
                        &source_commit,
                        source,
                        into,
                        &policy,
                        &gate_refs,
                        &s.who.agent,
                    )
                    .await?;
                    let outcome = match result.outcome {
                        Outcome::AlreadyMerged => "already_merged",
                        Outcome::FastForward => "fast_forward",
                        Outcome::Merged => "merged",
                    };
                    let mut text = format!("{outcome}: {into} is at {}", short(&result.head));
                    for path in &result.conflicts {
                        text.push_str(&format!("\nconflict on {path} (kept the value of {into}); see: jennydb conflicts --target {into}"));
                    }
                    Ok(Output::new(
                        json!({
                            "outcome": outcome,
                            "head": result.head.to_hex(),
                            "new_nodes": result.new_nodes,
                            "conflicts": result.conflicts,
                        }),
                        text,
                    ))
                }
            }
        }
        Command::MergeWorker { gates, once } => {
            let s = Session::open(cli).await?;
            let mut all = s.config.gates()?;
            for command in gates {
                let gate = CommandGate::new(command, None).map_err(|e| bad_input("gate", e))?;
                all.push(GateConfig { target: None, gate });
            }
            let config = WorkerConfig {
                author: s.who.agent.clone(),
                policy: s.config.policy()?,
                gates: all,
                ..Default::default()
            };
            let worker = Worker::new(s.store.clone(), config);
            if *once {
                let mut processed = 0;
                while worker.run_once().await?.is_some() {
                    processed += 1;
                }
                return Ok(Output::new(
                    json!({ "processed": processed }),
                    format!("processed {processed} merge request(s)"),
                ));
            }
            // Check once that the queue is usable (the right role, an initialized
            // database) before settling in.
            let mut processed = u64::from(worker.run_once().await?.is_some());
            eprintln!(
                "merge worker running as '{}'; stop with Ctrl-C",
                s.who.agent
            );
            let stop = async {
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{SignalKind, signal};
                    if let Ok(mut term) = signal(SignalKind::terminate()) {
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {}
                            _ = term.recv() => {}
                        }
                        return;
                    }
                }
                let _ = tokio::signal::ctrl_c().await;
            };
            tokio::pin!(stop);
            loop {
                tokio::select! {
                    _ = &mut stop => break,
                    result = worker.run_once() => match result {
                        Ok(Some(_)) => processed += 1,
                        Ok(None) => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
                        Err(e) => {
                            eprintln!("error[{}]: {} (will retry)", e.code, e.message);
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                    },
                }
            }
            Ok(Output::new(
                json!({ "processed": processed }),
                format!("processed {processed} merge request(s)"),
            ))
        }
        Command::Conflicts { target, status } => {
            let s = Session::open(cli).await?;
            if !["open", "resolved"].contains(&status.as_str()) {
                return Err(bad_input("status", "must be open or resolved"));
            }
            let found = jennydb_merge::conflicts(&s.store, target, status).await?;
            let show = |n: &Option<ObjectId>| n.as_ref().map_or("(not set)".to_owned(), short);
            let mut lines: Vec<String> = found
                .iter()
                .map(|c| {
                    format!(
                        "{} {}: ours {} / theirs {}",
                        c.id,
                        c.path,
                        show(&c.ours_node),
                        show(&c.theirs_node)
                    )
                })
                .collect();
            if lines.is_empty() {
                lines.push(format!("no {status} conflicts on {target}"));
            }
            let items: Vec<Value> = found
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "target": c.target,
                        "path": c.path,
                        "base_node": render::opt_id(c.base_node.as_ref()),
                        "ours_node": render::opt_id(c.ours_node.as_ref()),
                        "theirs_node": render::opt_id(c.theirs_node.as_ref()),
                        "status": c.status,
                    })
                })
                .collect();
            Ok(Output::new(json!({ "items": items }), lines.join("\n")))
        }
        Command::Resolve { id, node, delete } => {
            let s = Session::open(cli).await?;
            let chosen = match (node, delete) {
                (Some(n), false) => Some(s.store.resolve_node(n).await?),
                (None, true) => None,
                _ => return Err(bad_input("node", "give a node id, or --delete")),
            };
            let commit =
                jennydb_merge::resolve_conflict(&s.store, *id, chosen, &s.who.agent).await?;
            Ok(Output::new(
                json!({ "commit": commit.id.to_hex(), "conflict": id }),
                format!("conflict {id} resolved in commit {}", short(&commit.id)),
            ))
        }
        Command::Claim { key, ttl } => {
            let s = Session::open(cli).await?;
            let lease = s.store.claim_or_fail(key, &s.who.agent, *ttl).await?;
            Ok(Output::new(
                json!({ "claimed": true, "key": lease.key, "holder": lease.holder, "expires_at": lease.expires_at }),
                format!("claimed {} until {}", lease.key, lease.expires_at),
            ))
        }
        Command::Release { key } => {
            let s = Session::open(cli).await?;
            let released = s.store.release(key, &s.who.agent).await?;
            let text = if released {
                format!("released {key}")
            } else {
                format!("{key} was not held by '{}'", s.who.agent)
            };
            Ok(Output::new(
                json!({ "released": released, "key": key }),
                text,
            ))
        }
        Command::Gc { dry_run } => {
            let s = Session::open(cli).await?;
            let r = s.store.gc(*dry_run, s.config.grace()).await?;
            let verb = if r.dry_run { "would remove" } else { "removed" };
            Ok(Output::new(
                json!({
                    "dry_run": r.dry_run,
                    "expired_branches": r.expired_branches,
                    "commits": r.commits,
                    "nodes": r.nodes,
                    "objects": r.objects,
                    "bytes": r.bytes,
                }),
                format!(
                    "{verb} {} expired branch(es), {} commit(s), {} node(s), {} object(s), {} bytes",
                    r.expired_branches, r.commits, r.nodes, r.objects, r.bytes
                ),
            ))
        }
        Command::Hook(cmd) => {
            use tokio::io::AsyncReadExt;
            let mut input = Vec::new();
            if !matches!(cmd, HookCommand::Settings { .. }) {
                // A hook input is small; a hook that cannot read it does nothing.
                let _ = tokio::io::stdin().read_to_end(&mut input).await;
            }
            let raw = match cmd {
                HookCommand::Tag => hook::tag(&input).unwrap_or_default(),
                HookCommand::Record => {
                    let recorded = async {
                        let store = connect(cli.url.as_deref()).await?;
                        store.ensure_ready().await?;
                        let base = match cli.agent.as_deref().map(str::trim) {
                            Some(agent) if !agent.is_empty() => agent.to_owned(),
                            _ => store.whoami().await?,
                        };
                        hook::record(&store, &base, &input).await
                    }
                    .await;
                    // Never in the agent's way: say it on stderr, and succeed.
                    if let Err(e) = recorded {
                        eprintln!("jennydb hook record: {}: {}", e.code, e.message);
                    }
                    Vec::new()
                }
                HookCommand::Settings { ssh, env } => {
                    let settings = hook::settings(ssh.as_deref(), env);
                    let mut bytes = serde_json::to_vec_pretty(&settings).unwrap_or_default();
                    bytes.push(b'\n');
                    bytes
                }
            };
            Ok(Output {
                raw: Some(raw),
                ..Output::default()
            })
        }
        Command::Status => {
            let s = Session::open(cli).await?;
            let main = s.store.get_ref("main").await?;
            let stats = s.store.stats().await?;
            let db_user = s.store.whoami().await?;
            let (claims, claims_total) = s.store.leases(50).await?;
            let access = s.store.my_access().await?;
            let mut claim_lines = String::new();
            for (action, patterns) in [("branch", &access.branch), ("merge", &access.merge)] {
                if let Some(patterns) = patterns {
                    claim_lines.push_str(&format!(
                        "\nmay {action:<6}{}",
                        if patterns.is_empty() {
                            "nothing".to_owned()
                        } else {
                            patterns.join(", ")
                        }
                    ));
                }
            }
            for l in &claims {
                claim_lines.push_str(&format!(
                    "\nclaim     {}  {}  until {}",
                    l.key, l.holder, l.expires_at
                ));
            }
            if claims_total as usize > claims.len() {
                claim_lines.push_str(&format!("\n          ... {} claims in all", claims_total));
            }
            Ok(Output::new(
                json!({
                    "claims": claims
                        .iter()
                        .map(|l| json!({ "key": l.key, "holder": l.holder, "expires_at": l.expires_at }))
                        .collect::<Vec<_>>(),
                    "claims_total": claims_total,
                    "access": { "branch": access.branch, "merge": access.merge },
                    "agent": s.who.agent,
                    "model": s.who.model,
                    "db_user": db_user,
                    "main_head": main.commit_id.to_hex(),
                    "counts": { "nodes": stats.nodes, "commits": stats.commits, "branches": stats.refs },
                }),
                format!(
                    "agent     {}\ndb user   {db_user}\nmain      {}\nnodes     {}\ncommits   {}\nbranches  {}{claim_lines}",
                    s.who.agent,
                    short(&main.commit_id),
                    stats.nodes,
                    stats.commits,
                    stats.refs
                ),
            ))
        }
        Command::Stats => {
            let s = Session::open(cli).await?;
            let st = s.store.stats().await?;
            let ratio = st
                .dedup_ratio
                .map_or("-".to_owned(), |r| format!("{r:.2}x"));
            Ok(Output::new(
                json!({
                    "produced_bytes": st.produced_bytes,
                    "stored_bytes": st.stored_bytes,
                    "dedup_ratio": st.dedup_ratio,
                    "objects": st.objects,
                    "nodes": st.nodes,
                    "commits": st.commits,
                    "refs": st.refs,
                }),
                format!(
                    "produced      {} bytes\nstored        {} bytes\n\
                     produced/stored {ratio} (above 1: deduplication saves space; below 1: \
                     small facts, where each object's overhead outweighs it)\n\
                     objects       {}\nnodes         {}\ncommits       {}\nbranches/tags {}",
                    st.produced_bytes, st.stored_bytes, st.objects, st.nodes, st.commits, st.refs
                ),
            ))
        }
    }
}

/// Runs the command line and returns its exit code (SPEC 8.3). `args` are the arguments
/// as the operating system passes them: the first one is the name of the program.
///
/// Like any command line it owns the process while it runs: it reads standard input,
/// writes standard output and standard error, and ends the process itself for `--help`
/// and for usage errors (clap does, with code 2).
pub fn run_cli<I, T>(args: I) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    // `jennydb --version` and `-V`, as every command line tool answers them: the same
    // as `jennydb version`, which prints the format and schema versions too.
    // Only where the command would go, so that a value such as `--text -V` is left alone.
    let mut args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if let Some(arg) = args.iter_mut().skip(1).find(|a| *a != "--json")
        && (arg == "--version" || arg == "-V")
    {
        *arg = OsString::from("version");
    }
    let cli = Cli::parse_from(args);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("error[INTERNAL]: could not start the runtime: {e}");
            return ErrorCode::Internal.exit_code() as u8;
        }
    };
    let code = runtime.block_on(finish(&cli));
    // `mcp` can leave a read of standard input pending, which cannot be cancelled, and
    // dropping the runtime would wait for it. The command is done; do not wait.
    runtime.shutdown_background();
    code
}

/// Runs the command and prints what it produced.
async fn finish(cli: &Cli) -> u8 {
    let (envelope, text, raw, error) = match run(cli).await {
        Ok(Output {
            data,
            text,
            raw,
            failure: None,
        }) => (json!({ "ok": true, "data": data }), text, raw, None),
        // SPEC-GAP: when `doctor` finds a failure the envelope is an error envelope, but
        // it still carries the checks in `data`, because they are the point of the command.
        Ok(Output {
            data,
            text,
            failure: Some(e),
            ..
        }) => (
            json!({ "ok": false, "error": error_json(&e), "data": data }),
            text,
            None,
            Some(e),
        ),
        Err(e) => (
            json!({ "ok": false, "error": error_json(&e) }),
            String::new(),
            None,
            Some(e),
        ),
    };
    // write, not println: a closed pipe (`jennydb version | head -0`) must not panic.
    let mut stdout = std::io::stdout().lock();
    // `mcp` owns standard output while it runs; it never gets an envelope of its own.
    // Nor do hooks: Claude Code reads their standard output.
    if cli.json && !matches!(cli.command, Command::Mcp | Command::Hook(_)) {
        let _ = writeln!(stdout, "{envelope}");
    } else {
        if let Some(bytes) = raw {
            let _ = stdout.write_all(&bytes);
        } else if !text.is_empty() {
            let _ = writeln!(stdout, "{text}");
        }
        if let Some(e) = &error {
            eprintln!("error[{}]: {}\n  hint: {}", e.code, e.message, e.hint);
        }
    }
    let _ = stdout.flush();
    error.map_or(0, |e| e.code.exit_code() as u8)
}
