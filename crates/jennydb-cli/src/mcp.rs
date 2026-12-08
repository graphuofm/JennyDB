//! The MCP server (SPEC section 9): `jennydb mcp`, over standard input and output.
//!
//! Twelve tools. Every result is the same envelope as `--json` on the command line,
//! `{"ok": true, "data": ...}` or `{"ok": false, "error": {"code", "message", "hint"}}`,
//! both as structured content and as one block of JSON text. Failures are results with
//! `isError`, never protocol errors, so that the model reads the hint.
//!
//! Nothing here can write a protected branch, delete a branch or collect garbage.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine;
use jennydb_core::json::Json;
use jennydb_core::{Error, ErrorCode, NodeInput, ObjectId, prepare_node};
use jennydb_merge::{Gate, Outcome};
use jennydb_store::{CommitRequest, Identity, NodeFilter, NodeInfo, Store};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::render;

/// SPEC 9.2, word for word.
pub const INSTRUCTIONS: &str = "\
JennyDB stores your work as versioned, deduplicated facts in Postgres, shared with other agents.
Workflow:
1. Call jennydb_query on \"main\" first to see what is already known. Do not redo existing work.
2. Before starting a shared subtask, call jennydb_claim so no one else does it at the same time.
3. Call jennydb_branch once to get your own branch. Never write to main directly.
4. Save results with jennydb_put. Put the ids of the facts you used in derived_from.
5. When a piece of work is done, call jennydb_merge to submit your branch into main.
All writes are safe to retry. On any error, follow error.hint.";

/// SPEC 9.4: the limits of one `jennydb_put`.
const MAX_PUT_NODES: usize = 100;
const MAX_PUT_BYTES: usize = 16 << 20;
/// The longest line accepted from the client: any JSON encoding of `MAX_PUT_BYTES`.
const MAX_LINE_BYTES: usize = 8 * MAX_PUT_BYTES;
/// SPEC 9.4: `jennydb_read` returns this many characters unless told otherwise.
const DEFAULT_READ_CHARS: u32 = 4000;
/// The most content `jennydb_read` assembles. More than this does not belong in a
/// model's context; the command line (`jennydb cat`) has no such limit.
const MAX_READ_BYTES: u64 = 16 << 20;
/// SPEC 9.4: `jennydb_query` and `jennydb_log`.
const DEFAULT_LIMIT: u32 = 20;
const MAX_LIMIT: u32 = 100;
const DEFAULT_DIFF_LIMIT: u32 = 50;
const MAX_DIFF_LIMIT: u32 = 500;
const DEFAULT_DEPTH: u32 = 5;
const MAX_DEPTH: u32 = 50;
/// The longest a tool call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(300);
/// The most entries `jennydb_why` returns.
const MAX_TREE: usize = 200;
const MAX_RETRACTS: usize = 1000;
const DEFAULT_TTL_SECONDS: u32 = 600;
/// Days until a branch made here expires, unless the configuration says otherwise.
const DEFAULT_BRANCH_TTL_DAYS: u32 = 7;
/// Previews in lists that can be long (`jennydb_diff`, `jennydb_why`).
const SHORT_PREVIEW_CHARS: usize = 160;

// ---------------------------------------------------------------------------------------
// Arguments. The JSON Schemas the model sees are generated from these types, so every
// field has a description (SPEC 9.4). Unknown fields are refused: a misspelled name
// should come back as an error with a hint, not be ignored.
// ---------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusArgs {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BranchArgs {
    /// A short name for the piece of work, like "lemma-42". Your branch is then
    /// agents/<you>/<task>. Defaults to today's date.
    task: Option<String>,
    /// The full branch name to use instead of agents/<you>/<task>. Rarely needed.
    name: Option<String>,
    /// The branch, tag or commit id to start from. Defaults to "main".
    from: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PutArgs {
    /// The branch to write to. Defaults to your default branch (see jennydb_branch).
    branch: Option<String>,
    /// The facts to save, at most 100 per call and 16 MiB in total.
    nodes: Vec<PutNode>,
    /// A one-line description of this commit.
    message: Option<String>,
    /// Any unique string. Retrying the same call with the same key returns the first
    /// result instead of committing twice. Use a new key for new work.
    idempotency_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
struct PutNode {
    /// What kind of fact this is, like "claim", "result", "plan" or "note". Lowercase
    /// letters, digits, '.', '_' and '-'.
    kind: String,
    /// The content. A string is stored as text; an object or array is stored as JSON;
    /// binary data is given as {"base64": "..."}.
    content: Option<Value>,
    /// The media type of the content, like "text/markdown". Defaults to "text/plain"
    /// for strings and "application/json" for objects and arrays.
    content_type: Option<String>,
    /// Small searchable attributes, like {"topic": "lemma-42", "step": 3}.
    /// jennydb_query can filter on them.
    attrs: Option<Map<String, Value>>,
    /// The ids of the facts this one is based on, as returned by jennydb_query or by
    /// an earlier jennydb_put (not facts from this same call). Full ids or prefixes of
    /// at least 8 characters.
    derived_from: Option<Vec<String>>,
    /// A name for this fact on the branch, like "plan/current". Writing the same path
    /// again replaces what it points to; jennydb_read can read by path.
    path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RetractArgs {
    /// The branch to change. Defaults to your default branch (see jennydb_branch).
    branch: Option<String>,
    /// The ids of the facts to withdraw. Full ids or prefixes of at least 8 characters.
    node_ids: Vec<String>,
    /// A one-line reason, kept in the history.
    message: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QueryArgs {
    /// The branch, tag or commit id to look at. Defaults to "main".
    #[serde(rename = "ref")]
    reference: Option<String>,
    /// Only facts of this kind, like "claim".
    kind: Option<String>,
    /// Only facts whose attrs contain these values, like {"topic": "lemma-42"}.
    #[serde(rename = "where")]
    where_attrs: Option<Map<String, Value>>,
    /// How many facts to return. Defaults to 20, at most 100.
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// The next_cursor of the previous page, to continue from there.
    cursor: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    /// The id of the fact to read: a full id or a prefix of at least 8 characters.
    /// Give either node_id or path.
    node_id: Option<String>,
    /// With path: the branch, tag or commit id on which to look the path up. Defaults
    /// to "main".
    #[serde(rename = "ref")]
    reference: Option<String>,
    /// A named path like "plan/current", instead of node_id.
    path: Option<String>,
    /// Return the whole content instead of the first max_chars characters.
    full: Option<bool>,
    /// How many characters of content to return when full is not set. Defaults to 4000.
    #[schemars(range(min = 1))]
    max_chars: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LogArgs {
    /// The branch, tag or commit id whose history to show. Defaults to "main".
    #[serde(rename = "ref")]
    reference: Option<String>,
    /// How many commits to return, newest first. Defaults to 20, at most 100.
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    /// The first branch, tag or commit id, like "main".
    a: String,
    /// The second branch, tag or commit id, like your own branch.
    b: String,
    /// How many facts to list on each side. Defaults to 50, at most 500.
    #[schemars(range(min = 1, max = 500))]
    limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WhyArgs {
    /// The id of the fact to explain: a full id or a prefix of at least 8 characters.
    node_id: String,
    /// How many levels of sources to follow. Defaults to 5, at most 50.
    #[schemars(range(min = 0, max = 50))]
    depth: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MergeArgs {
    /// The branch to submit. Defaults to your default branch (see jennydb_branch).
    source: Option<String>,
    /// The branch to merge into. Defaults to "main".
    into: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MergeStatusArgs {
    /// The request_id returned by jennydb_merge.
    request_id: i64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClaimArgs {
    /// A name for the task that every agent would use for it, like "lemma-42".
    key: String,
    /// Seconds until the claim expires by itself. Defaults to 600. Claim again to extend.
    #[schemars(range(min = 1))]
    ttl_seconds: Option<u32>,
    /// Set to true to give the claim back instead of taking it.
    release: Option<bool>,
}

// ---------------------------------------------------------------------------------------
// The tool list
// ---------------------------------------------------------------------------------------

/// The JSON Schema of an argument type, in the plainest form: no `$schema`, no title,
/// no `$ref`, no invented formats, and optional fields as `"type": "string"` rather
/// than `"type": ["string", "null"]`, which some model providers do not accept. (A null
/// is still accepted when it arrives.)
fn schema_of<T: JsonSchema>() -> Arc<JsonObject> {
    let mut settings = schemars::generate::SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    let schema = settings.into_generator().into_root_schema_for::<T>();
    let mut value = schema.to_value();
    fn plain(value: &mut Value) {
        match value {
            Value::Object(object) => {
                if let Some(Value::Array(types)) = object.get("type") {
                    let kept: Vec<Value> = types.iter().filter(|t| *t != "null").cloned().collect();
                    if let [one] = kept.as_slice() {
                        object.insert("type".to_owned(), one.clone());
                    }
                }
                // "uint32" and the like are not formats JSON Schema defines.
                if object.get("type").is_some_and(|t| t == "integer") {
                    object.remove("format");
                }
                // Doc comments are wrapped; descriptions are single paragraphs.
                if let Some(Value::String(text)) = object.get_mut("description") {
                    *text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                }
                object.values_mut().for_each(plain);
            }
            Value::Array(items) => items.iter_mut().for_each(plain),
            _ => {}
        }
    }
    plain(&mut value);
    let mut object = match value {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    object.remove("$schema");
    object.remove("title");
    // Clients expect an object schema even for a tool without arguments.
    object
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    Arc::new(object)
}

/// The twelve tools. The descriptions are SPEC 9.3, word for word.
pub fn tools() -> Vec<Tool> {
    fn tool<T: JsonSchema>(name: &'static str, description: &'static str, writes: bool) -> Tool {
        // Hints for clients that ask before running tools: nothing here destroys data,
        // every write is safe to repeat, and the only thing touched is the database.
        let annotations = ToolAnnotations::new()
            .read_only(!writes)
            .destructive(false)
            .idempotent(true)
            .open_world(false);
        Tool::new(name, description, schema_of::<T>()).with_annotations(annotations)
    }
    vec![
        tool::<StatusArgs>(
            "jennydb_status",
            "Show who you are, your default branch, and the latest state of main. Call this first if unsure.",
            false,
        ),
        tool::<BranchArgs>(
            "jennydb_branch",
            "Get your own working branch, creating it from main if needed. Returns the branch name to use in other tools.",
            true,
        ),
        tool::<PutArgs>(
            "jennydb_put",
            "Save one or more facts to your branch and commit them in one step. Identical content is stored once. Use derived_from to cite the facts each one is based on.",
            true,
        ),
        tool::<RetractArgs>(
            "jennydb_retract",
            "Mark facts on your branch as withdrawn, for example when they turn out to be wrong. History is kept.",
            true,
        ),
        tool::<QueryArgs>(
            "jennydb_query",
            "List facts visible on a branch, newest first. Filter by kind or by attribute values. Returns previews, not full content.",
            false,
        ),
        tool::<ReadArgs>(
            "jennydb_read",
            "Read the content of one fact, by id or by named path. Long content is truncated unless full is true.",
            false,
        ),
        tool::<LogArgs>("jennydb_log", "Show recent commits on a branch.", false),
        tool::<DiffArgs>(
            "jennydb_diff",
            "Show which facts exist on one branch but not the other.",
            false,
        ),
        tool::<WhyArgs>(
            "jennydb_why",
            "Explain where a fact came from: the facts it was derived from, and which agent and model produced each.",
            false,
        ),
        tool::<MergeArgs>(
            "jennydb_merge",
            "Submit a branch to be merged into main (or another target). Protected targets go through a review queue; check progress with jennydb_merge_status.",
            true,
        ),
        tool::<MergeStatusArgs>(
            "jennydb_merge_status",
            "Check a merge request: queued, running, done, or failed with a reason.",
            false,
        ),
        tool::<ClaimArgs>(
            "jennydb_claim",
            "Claim a task key so other agents skip it, or release it when done. Claims expire automatically.",
            true,
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------------------

/// What the server was started with.
pub struct Settings {
    pub url: Option<String>,
    /// `JENNYDB_AGENT`, if set.
    pub agent: Option<String>,
    pub model: Option<String>,
    pub config: Option<PathBuf>,
}

/// The database and the configuration, once the first tool call has connected.
struct Ready {
    store: Store,
    config: Config,
}

/// The branch used when a tool is called without one.
#[derive(Default)]
struct DefaultBranch {
    name: Option<String>,
    /// True once `jennydb_branch` has been called: from then on the default is fixed.
    chosen: bool,
}

pub struct Server {
    settings: Settings,
    ready: tokio::sync::OnceCell<Ready>,
    agent: OnceLock<String>,
    session: String,
    default_branch: tokio::sync::Mutex<DefaultBranch>,
}

fn random(digits: usize) -> String {
    // The standard library seeds every RandomState from the operating system; that is
    // random enough to tell two agents apart, which is all this is for.
    let n = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let hex = format!("{n:016x}");
    hex[..digits.min(16)].to_owned()
}

/// `text` reduced to what a ref name segment allows.
fn segment(text: &str) -> String {
    let mapped: String = text
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut out = String::new();
    for c in mapped.chars() {
        if !(c == '-' && out.ends_with('-')) {
            out.push(c);
        }
    }
    out.trim_matches('-').chars().take(64).collect()
}

/// Today's date in UTC as YYYYMMDD.
fn today() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    render::rfc3339(ms)
        .chars()
        .take(10)
        .filter(char::is_ascii_digit)
        .collect()
}

fn bad(field: &str, reason: impl std::fmt::Display) -> Error {
    Error::invalid_argument(field, reason)
}

/// The arguments of a call as the type of the tool. What does not fit is reported the
/// way every other mistake is, not as a protocol error.
fn parse<T: DeserializeOwned>(arguments: JsonObject) -> Result<T, Error> {
    serde_path_to_error::deserialize(Value::Object(arguments)).map_err(|e| {
        // Name the field that is wrong ("limit", "nodes[2].kind"), so the hint is
        // "Field limit: ..." and the model can fix exactly that.
        let path = e.path().to_string();
        let field = if path == "." { "arguments" } else { &path };
        bad(field, e.inner())
    })
}

fn too_large(what: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorCode::PayloadTooLarge,
        format!("{what}."),
        "Split into batches of at most 100 facts and 16 MiB.",
    )
}

/// An error about one entry of `nodes`, saying which.
fn at_node(index: usize, e: Error) -> Error {
    Error::new(e.code, format!("nodes[{index}]: {}", e.message), e.hint)
}

fn shorten(text: &str, chars: usize) -> String {
    let mut out: String = text.chars().take(chars).collect();
    if text.chars().nth(chars).is_some() {
        out.push('…');
    }
    out
}

/// A node for long lists: no attrs, a short preview.
fn brief(n: &NodeInfo) -> Value {
    json!({
        "id": n.id.to_hex(),
        "short_id": n.id.short(),
        "kind": n.kind,
        "preview": n.preview.as_deref().map(|p| shorten(p, SHORT_PREVIEW_CHARS)),
    })
}

impl Server {
    pub fn new(settings: Settings) -> Server {
        let session = std::env::var("JENNYDB_SESSION")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("mcp-{}", random(12)));
        Server {
            settings,
            ready: tokio::sync::OnceCell::new(),
            agent: OnceLock::new(),
            session,
            default_branch: tokio::sync::Mutex::new(DefaultBranch::default()),
        }
    }

    /// Connects on the first call, and again on a later call if that failed: a model
    /// that is told `NOT_INITIALIZED` can ask for `jennydb init` and then carry on.
    async fn ready(&self) -> Result<&Ready, Error> {
        self.ready
            .get_or_try_init(|| async {
                let config = Config::load(self.settings.config.as_deref())?;
                let store = crate::connect(self.settings.url.as_deref()).await?;
                store.ensure_ready().await?;
                Ok(Ready { store, config })
            })
            .await
    }

    /// Who is writing: `JENNYDB_AGENT`, or the name of the MCP client with a random
    /// suffix (SPEC section 2). Decided once.
    fn identity(&self, client: Option<&str>) -> Identity {
        let agent = self.agent.get_or_init(|| {
            match self
                .settings
                .agent
                .as_deref()
                .map(str::trim)
                .filter(|a| !a.is_empty())
            {
                Some(agent) => agent.to_owned(),
                None => {
                    let name = segment(&client.unwrap_or_default().to_ascii_lowercase());
                    let name: String = name.chars().take(32).collect();
                    let name = if name.is_empty() { "agent" } else { &name };
                    format!("{name}-{}", random(6))
                }
            }
        });
        Identity {
            agent: agent.clone(),
            model: self.settings.model.clone(),
            session: Some(self.session.clone()),
        }
    }

    fn ttl_days(ready: &Ready) -> Option<u32> {
        Some(
            ready
                .config
                .gc
                .branch_ttl_days
                .unwrap_or(DEFAULT_BRANCH_TTL_DAYS),
        )
    }

    /// The agent's name as a segment of a branch name.
    fn agent_segment(who: &Identity) -> String {
        let agent = segment(&who.agent);
        if agent.is_empty() {
            "agent".to_owned()
        } else {
            agent
        }
    }

    /// The name was made from the agent's own name, and someone else has it. Omitting
    /// the name, which is what the usual hint suggests, is what just failed.
    fn taken(e: Error, name: &str) -> Error {
        if e.code != ErrorCode::RefExists {
            return e;
        }
        Error::new(
            ErrorCode::RefExists,
            format!("Branch '{name}' already exists and belongs to another database role."),
            "Call jennydb_branch with a different task to get a branch of your own.",
        )
    }

    /// `agents/<agent>/<task>`; the task defaults to today's date.
    fn branch_name(who: &Identity, task: Option<&str>) -> Result<String, Error> {
        let agent = Self::agent_segment(who);
        let task = match task.map(str::trim).filter(|t| !t.is_empty()) {
            None => today(),
            Some(task) => {
                let cleaned = segment(task);
                if cleaned.is_empty() {
                    return Err(bad(
                        "task",
                        "must contain letters or digits, like 'lemma-42'",
                    ));
                }
                cleaned
            }
        };
        Ok(format!("agents/{agent}/{task}"))
    }

    /// The branch to use when a tool is called without one, created from main if this
    /// is the first time it is needed.
    async fn default_branch(&self, ready: &Ready, who: &Identity) -> Result<String, Error> {
        let mut state = self.default_branch.lock().await;
        if let Some(name) = &state.name {
            return Ok(name.clone());
        }
        let name = Self::branch_name(who, None)?;
        let (branch, _) = ready
            .store
            .create_branch(&name, "main", Self::ttl_days(ready))
            .await
            .map_err(|e| Self::taken(e, &name))?;
        state.name = Some(branch.name.clone());
        Ok(branch.name)
    }

    async fn branch_or_default(
        &self,
        ready: &Ready,
        who: &Identity,
        branch: Option<String>,
    ) -> Result<String, Error> {
        match branch.filter(|b| !b.trim().is_empty()) {
            Some(branch) => Ok(branch),
            None => self.default_branch(ready, who).await,
        }
    }

    /// Runs one tool and returns the `data` of its envelope.
    pub async fn call(
        &self,
        tool: &str,
        arguments: JsonObject,
        client: Option<&str>,
    ) -> Result<Value, Error> {
        if !tools().iter().any(|t| t.name == tool) {
            return Err(bad(
                "name",
                format_args!("there is no tool '{}'", shorten(tool, 64)),
            ));
        }
        // Arguments first: a call that cannot work should say so even when the database
        // is unreachable.
        match tool {
            "jennydb_status" => {
                let args = parse::<StatusArgs>(arguments)?;
                self.status(args, client).await
            }
            "jennydb_branch" => {
                let args = parse::<BranchArgs>(arguments)?;
                self.branch(args, client).await
            }
            "jennydb_put" => {
                let args = parse::<PutArgs>(arguments)?;
                self.put(args, client).await
            }
            "jennydb_retract" => {
                let args = parse::<RetractArgs>(arguments)?;
                self.retract(args, client).await
            }
            "jennydb_query" => {
                let args = parse::<QueryArgs>(arguments)?;
                self.query(args).await
            }
            "jennydb_read" => {
                let args = parse::<ReadArgs>(arguments)?;
                self.read(args).await
            }
            "jennydb_log" => {
                let args = parse::<LogArgs>(arguments)?;
                self.log(args).await
            }
            "jennydb_diff" => {
                let args = parse::<DiffArgs>(arguments)?;
                self.diff(args).await
            }
            "jennydb_why" => {
                let args = parse::<WhyArgs>(arguments)?;
                self.why(args).await
            }
            "jennydb_merge" => {
                let args = parse::<MergeArgs>(arguments)?;
                self.merge(args, client).await
            }
            "jennydb_merge_status" => {
                let args = parse::<MergeStatusArgs>(arguments)?;
                self.merge_status(args).await
            }
            _ => {
                let args = parse::<ClaimArgs>(arguments)?;
                self.claim(args, client).await
            }
        }
    }

    async fn status(&self, _args: StatusArgs, client: Option<&str>) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let who = self.identity(client);
        let main = ready.store.get_ref("main").await?;
        let stats = ready.store.stats().await?;
        let db_user = ready.store.whoami().await?;
        // Reported, not created: looking around should not leave a branch behind.
        let default_branch = match self.default_branch.lock().await.name.clone() {
            Some(name) => name,
            None => Self::branch_name(&who, None)?,
        };
        let prefix = format!("agents/{}/", Self::agent_segment(&who));
        let mine = ready.store.list_refs(Some(&prefix), 20, None).await?;
        Ok(json!({
            "agent": who.agent,
            "model": who.model,
            "db_user": db_user,
            "default_branch": default_branch,
            "your_branches": mine.items.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
            "main_head": main.commit_id.to_hex(),
            "counts": { "nodes": stats.nodes, "commits": stats.commits, "branches": stats.refs },
        }))
    }

    async fn branch(&self, args: BranchArgs, client: Option<&str>) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let who = self.identity(client);
        let (name, named) = match args
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            Some(name) => (name.to_owned(), true),
            None => (Self::branch_name(&who, args.task.as_deref())?, false),
        };
        let from = args
            .from
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .unwrap_or("main");
        let (branch, created) = ready
            .store
            .create_branch(&name, from, Self::ttl_days(ready))
            .await
            .map_err(|e| if named { e } else { Self::taken(e, &name) })?;
        // The owner of the database owns main too. It is still not a working branch:
        // nothing can be written to it here.
        if branch.protected {
            return Err(Error::new(
                ErrorCode::RefProtected,
                format!("Branch '{}' is protected.", branch.name),
                "Omit name to get your own branch (jennydb_branch), then submit it with jennydb_merge.",
            ));
        }
        // SPEC 9.4: the default branch is settled by the first call of this tool. Later
        // calls can make more branches; those are used by naming them.
        let mut state = self.default_branch.lock().await;
        let mut result = json!({
            "branch": branch.name,
            "head": branch.commit_id.to_hex(),
            "created": created,
        });
        if !state.chosen {
            // Writes made before this call, without a branch, went to a branch named
            // after the date. Say so, or that work is easy to leave behind.
            if let Some(earlier) = state.name.as_ref().filter(|n| **n != branch.name) {
                result["note"] = Value::String(format!(
                    "Your earlier writes without a branch are on {earlier}. Submit that branch too: jennydb_merge with source \"{earlier}\"."
                ));
            }
            state.name = Some(branch.name.clone());
            state.chosen = true;
        }
        result["default_branch"] = json!(state.name);
        Ok(result)
    }

    async fn put(&self, args: PutArgs, client: Option<&str>) -> Result<Value, Error> {
        if args.nodes.is_empty() {
            return Err(bad("nodes", "must contain at least one fact"));
        }
        if args.nodes.len() > MAX_PUT_NODES {
            return Err(too_large(format_args!(
                "{} facts in one call, more than the limit of {MAX_PUT_NODES}",
                args.nodes.len()
            )));
        }
        // Content as bytes, counted before anything touches the database.
        let mut contents = Vec::with_capacity(args.nodes.len());
        let mut total = 0usize;
        for (index, node) in args.nodes.iter().enumerate() {
            let content = match &node.content {
                None | Some(Value::Null) => (None, node.content_type.clone()),
                Some(value) => {
                    let (bytes, content_type) =
                        crate::import_content(value, None, node.content_type.as_deref())
                            .map_err(|e| at_node(index, e))?;
                    total = total.saturating_add(bytes.len());
                    (Some(bytes), content_type)
                }
            };
            contents.push(content);
        }
        if total > MAX_PUT_BYTES {
            return Err(too_large(format_args!(
                "{total} bytes of content in one call, more than the limit of {MAX_PUT_BYTES}"
            )));
        }

        let ready = self.ready().await?;
        let who = self.identity(client);
        let branch = self.branch_or_default(ready, &who, args.branch).await?;
        // Before uploading anything: a commit that cannot succeed should not leave data
        // behind for the garbage collector.
        ready.store.check_committable(&branch).await?;

        let mut resolved: HashMap<String, ObjectId> = HashMap::new();
        let mut prepared = Vec::with_capacity(args.nodes.len());
        let mut paths: Vec<(String, Option<ObjectId>)> = Vec::new();
        for (index, (node, (content, content_type))) in args.nodes.iter().zip(&contents).enumerate()
        {
            let mut derived = Vec::new();
            for source in node.derived_from.iter().flatten() {
                let id = match resolved.get(source) {
                    Some(id) => *id,
                    None => {
                        let id = ready
                            .store
                            .resolve_node(source)
                            .await
                            .map_err(|e| at_node(index, e))?;
                        resolved.insert(source.clone(), id);
                        id
                    }
                };
                derived.push(id);
            }
            let attrs = node
                .attrs
                .as_ref()
                .filter(|a| !a.is_empty())
                .map(|a| Value::Object(a.clone()).to_string());
            let made = prepare_node(&NodeInput {
                kind: &node.kind,
                content: content.as_deref(),
                content_type: content_type.as_deref(),
                attrs: attrs.as_deref(),
                derived_from: &derived,
                ..NodeInput::new(&node.kind)
            })
            .map_err(|e| at_node(index, e))?;
            if let Some(path) = node.path.as_deref().filter(|p| !p.is_empty()) {
                paths.push((path.to_owned(), Some(made.id)));
            }
            prepared.push(made);
        }

        let report = ready.store.write_nodes(&prepared).await?;
        let adds: Vec<ObjectId> = prepared.iter().map(|n| n.id).collect();
        let commit = ready
            .store
            .commit(
                &who,
                &CommitRequest {
                    branch: &branch,
                    adds: &adds,
                    paths: &paths,
                    message: args.message.as_deref(),
                    idempotency_key: args.idempotency_key.as_deref(),
                    ..Default::default()
                },
            )
            .await?;
        let nodes: Vec<Value> = prepared
            .iter()
            .map(|n| {
                json!({
                    "id": n.id.to_hex(),
                    "short_id": n.id.short(),
                    "deduped": !report.new_node_ids.contains(&n.id),
                })
            })
            .collect();
        Ok(json!({ "commit": commit.id.to_hex(), "branch": branch, "nodes": nodes }))
    }

    async fn retract(&self, args: RetractArgs, client: Option<&str>) -> Result<Value, Error> {
        if args.node_ids.is_empty() {
            return Err(bad("node_ids", "must contain at least one id"));
        }
        if args.node_ids.len() > MAX_RETRACTS {
            return Err(bad(
                "node_ids",
                format_args!("at most {MAX_RETRACTS} ids in one call"),
            ));
        }
        let ready = self.ready().await?;
        let who = self.identity(client);
        let branch = self.branch_or_default(ready, &who, args.branch).await?;
        ready.store.check_committable(&branch).await?;
        let mut retracts = Vec::with_capacity(args.node_ids.len());
        for id in &args.node_ids {
            let id = ready.store.resolve_node(id).await?;
            if !retracts.contains(&id) {
                retracts.push(id);
            }
        }
        let commit = ready
            .store
            .commit(
                &who,
                &CommitRequest {
                    branch: &branch,
                    retracts: &retracts,
                    message: args.message.as_deref(),
                    ..Default::default()
                },
            )
            .await?;
        Ok(json!({
            "commit": commit.id.to_hex(),
            "branch": branch,
            "retracted": retracts.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
        }))
    }

    async fn query(&self, args: QueryArgs) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let reference = args.reference.as_deref().unwrap_or("main");
        let where_attrs = args
            .where_attrs
            .filter(|w| !w.is_empty())
            .map(|w| Value::Object(w).to_string());
        let filter = NodeFilter {
            kind: args.kind.as_deref().filter(|k| !k.is_empty()),
            where_attrs: where_attrs.as_deref(),
        };
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let page = ready
            .store
            .nodes(reference, &filter, limit as usize, args.cursor.as_deref())
            .await?;
        Ok(json!({
            "items": page.items.iter().map(render::node).collect::<Vec<_>>(),
            "next_cursor": page.next_cursor,
        }))
    }

    async fn read(&self, args: ReadArgs) -> Result<Value, Error> {
        let node_id = args.node_id.as_deref().filter(|s| !s.trim().is_empty());
        let path = args.path.as_deref().filter(|s| !s.trim().is_empty());
        let ready = self.ready().await?;
        let id = match (node_id, path) {
            (Some(_), Some(_)) => {
                return Err(bad("node_id", "give either node_id or path, not both"));
            }
            (None, None) => {
                return Err(bad(
                    "node_id",
                    "give node_id, or path (with ref) to read by name",
                ));
            }
            (Some(id), None) => ready.store.resolve_node(id).await?,
            (None, Some(path)) => {
                let reference = args.reference.as_deref().unwrap_or("main");
                ready.store.path(reference, path).await?.ok_or_else(|| {
                    Error::new(
                        ErrorCode::NodeNotFound,
                        format!(
                            "Nothing is stored at path '{}' on '{}'.",
                            shorten(path, 80),
                            shorten(reference, 80)
                        ),
                        "Check the path and the ref, or find the fact with jennydb_query.",
                    )
                })?
            }
        };
        let info = ready.store.node_info(&id).await?;
        let full = args.full.unwrap_or(false);
        let max_chars = args.max_chars.unwrap_or(DEFAULT_READ_CHARS).max(1) as usize;
        // The preview is the beginning of the content; it would only repeat it.
        let mut node = render::node(&info);
        if let Some(object) = node.as_object_mut() {
            object.remove("preview");
        }

        let size = info.size.unwrap_or(0);
        if size > MAX_READ_BYTES {
            if full {
                return Err(too_large(format_args!(
                    "The content of {} is {size} bytes, more than jennydb_read returns ({MAX_READ_BYTES})",
                    id.short()
                ))
                .with_hint(format!(
                    "Read it without full to get the beginning, or use the command line: jennydb cat {}.",
                    id.short()
                )));
            }
            // SPEC-GAP: content too large to assemble here is answered from the stored
            // preview, which is its first 500 characters.
            let preview = info.preview.as_deref().unwrap_or("");
            return Ok(json!({
                "node": node,
                "content": shorten_exact(preview, max_chars),
                "truncated": true,
            }));
        }
        let Some(bytes) = ready.store.read_node_content(&id, MAX_READ_BYTES).await? else {
            return Ok(json!({ "node": node, "content": null, "truncated": false }));
        };
        let (content, truncated) = match std::str::from_utf8(&bytes) {
            Ok(text) if full => (Value::String(text.to_owned()), false),
            Ok(text) => {
                let truncated = text.chars().nth(max_chars).is_some();
                (Value::String(shorten_exact(text, max_chars)), truncated)
            }
            Err(_) if full => (render::content(&bytes), false),
            Err(_) => {
                // Binary content: max_chars counts the base64 characters returned. Always
                // base64, also when the part that is returned happens to be valid text:
                // the same fact must not change shape with the length asked for.
                let keep = (max_chars / 4 * 3).max(3).min(bytes.len());
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes[..keep]);
                (json!({ "base64": encoded }), keep < bytes.len())
            }
        };
        Ok(json!({ "node": node, "content": content, "truncated": truncated }))
    }

    async fn log(&self, args: LogArgs) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let reference = args.reference.as_deref().unwrap_or("main");
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let commits = ready.store.log(reference, limit as usize).await?;
        Ok(json!({ "commits": commits.iter().map(render::commit).collect::<Vec<_>>() }))
    }

    async fn diff(&self, args: DiffArgs) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let limit = args
            .limit
            .unwrap_or(DEFAULT_DIFF_LIMIT)
            .clamp(1, MAX_DIFF_LIMIT) as usize;
        let diff = ready.store.diff(&args.a, &args.b).await?;
        let shown_a = &diff.only_in_a[..diff.only_in_a.len().min(limit)];
        let shown_b = &diff.only_in_b[..diff.only_in_b.len().min(limit)];
        let ids: Vec<ObjectId> = shown_a.iter().chain(shown_b).copied().collect();
        let infos: HashMap<ObjectId, NodeInfo> = ready
            .store
            .node_infos(&ids)
            .await?
            .into_iter()
            .map(|n| (n.id, n))
            .collect();
        let show = |ids: &[ObjectId]| -> Vec<Value> {
            ids.iter()
                .map(|id| match infos.get(id) {
                    Some(info) => brief(info),
                    None => json!({ "id": id.to_hex(), "short_id": id.short() }),
                })
                .collect()
        };
        let path_changes: Vec<Value> = diff
            .path_changes
            .iter()
            .take(limit)
            .map(|(path, a, b)| {
                json!({ "path": path, "a": render::opt_id(a.as_ref()), "b": render::opt_id(b.as_ref()) })
            })
            .collect();
        Ok(json!({
            "only_in_a": show(shown_a),
            "only_in_b": show(shown_b),
            "path_changes": path_changes,
            "counts": {
                "only_in_a": diff.only_in_a.len(),
                "only_in_b": diff.only_in_b.len(),
                "path_changes": diff.path_changes.len(),
            },
            "truncated": diff.only_in_a.len() > limit
                || diff.only_in_b.len() > limit
                || diff.path_changes.len() > limit,
        }))
    }

    async fn why(&self, args: WhyArgs) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let id = ready.store.resolve_node(&args.node_id).await?;
        let depth = args.depth.unwrap_or(DEFAULT_DEPTH).min(MAX_DEPTH);
        let tree = ready.store.derivation(&id, depth).await?;
        let truncated = tree.len() > MAX_TREE;
        let tree = &tree[..tree.len().min(MAX_TREE)];
        let ids: Vec<ObjectId> = tree.iter().map(|(n, _)| n.id).collect();
        let attestations = ready.store.attestations(&ids).await?;
        let items: Vec<Value> = tree
            .iter()
            .map(|(info, level)| {
                let mut node = render::node(info);
                if let Some(preview) = &info.preview {
                    node["preview"] = Value::String(shorten(preview, SHORT_PREVIEW_CHARS));
                }
                json!({
                    "node": node,
                    "depth": level,
                    "attestations": attestations
                        .iter()
                        .filter(|a| a.node_id == info.id)
                        .map(render::attestation)
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        Ok(json!({ "tree": items, "truncated": truncated }))
    }

    async fn merge(&self, args: MergeArgs, client: Option<&str>) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let who = self.identity(client);
        let source = match args.source.filter(|s| !s.trim().is_empty()) {
            Some(source) => source,
            None => self
                .default_branch
                .lock()
                .await
                .name
                .clone()
                .ok_or_else(|| {
                    bad(
                        "source",
                        "you have no branch yet; get one with jennydb_branch and save your work with jennydb_put first",
                    )
                })?,
        };
        let into = args
            .into
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("main");
        let target = ready.store.get_ref(into).await?;
        if target.protected {
            // The merge worker does it, with its own policy and gates.
            let request =
                jennydb_merge::enqueue(&ready.store, &source, into, None, &who.agent).await?;
            return Ok(json!({
                "request_id": request.id,
                "status": request.status,
                "result_commit": render::opt_id(request.result_commit.as_ref()),
                "source": request.source,
                "into": request.target,
            }));
        }
        // SPEC-GAP: a target that is not protected has no review queue to wait in, so it
        // is merged here and now, which the database allows only for the branch's owner.
        let source_commit = ready.store.resolve_commit(&source).await?;
        let gates: Vec<_> = ready
            .config
            .gates()?
            .into_iter()
            .filter(|g| g.target.as_deref().is_none_or(|t| t == into))
            .map(|g| g.gate)
            .collect();
        let gate_refs: Vec<&dyn Gate> = gates.iter().map(|g| g as &dyn Gate).collect();
        let policy = ready.config.policy()?;
        let result = jennydb_merge::merge(
            &ready.store,
            &source_commit,
            &source,
            into,
            &policy,
            &gate_refs,
            &who.agent,
        )
        .await?;
        Ok(json!({
            "request_id": null,
            "status": "done",
            "result_commit": result.head.to_hex(),
            "source": source,
            "into": into,
            "outcome": match result.outcome {
                Outcome::AlreadyMerged => "already_merged",
                Outcome::FastForward => "fast_forward",
                Outcome::Merged => "merged",
            },
            "conflicts": result.conflicts,
        }))
    }

    async fn merge_status(&self, args: MergeStatusArgs) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let r = jennydb_merge::request_status(&ready.store, args.request_id).await?;
        let error = r
            .error_code
            .as_ref()
            .map(|code| json!({ "code": code, "hint": r.error_detail }));
        Ok(json!({
            "request_id": r.id,
            "status": r.status,
            "result_commit": render::opt_id(r.result_commit.as_ref()),
            "error": error,
            "source": r.source,
            "into": r.target,
        }))
    }

    async fn claim(&self, args: ClaimArgs, client: Option<&str>) -> Result<Value, Error> {
        let ready = self.ready().await?;
        let who = self.identity(client);
        if args.release.unwrap_or(false) {
            let released = ready.store.release(&args.key, &who.agent).await?;
            return Ok(json!({
                "claimed": false,
                "released": released,
                "holder": null,
                "expires_at": null,
            }));
        }
        let ttl = args.ttl_seconds.unwrap_or(DEFAULT_TTL_SECONDS);
        if let Some(lease) = ready.store.claim(&args.key, &who.agent, ttl).await? {
            return Ok(json!({
                "claimed": true,
                "holder": lease.holder,
                "expires_at": lease.expires_at,
            }));
        }
        // Held by someone else. That is an answer, not a failure: the agent asked
        // whether the task is free.
        let held = ready.store.lease(&args.key).await?;
        Ok(json!({
            "claimed": false,
            "holder": held.as_ref().map(|l| l.holder.clone()),
            "expires_at": held.as_ref().map(|l| l.expires_at.clone()),
            "note": "Another agent holds this task. Pick another task, or check back later.",
        }))
    }
}

/// The first `chars` characters of `text`, with nothing added.
fn shorten_exact(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

trait WithHint {
    fn with_hint(self, hint: String) -> Self;
}

impl WithHint for Error {
    fn with_hint(mut self, hint: String) -> Error {
        self.hint = hint;
        self
    }
}

/// The envelope of SPEC section 2 as a tool result.
fn envelope(result: Result<Value, Error>) -> CallToolResult {
    match result {
        Ok(data) => CallToolResult::structured(json!({ "ok": true, "data": data })),
        Err(e) => {
            CallToolResult::structured_error(json!({ "ok": false, "error": crate::error_json(&e) }))
        }
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("jennydb", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools().into_iter().find(|t| t.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let client = context
            .peer
            .peer_info()
            .map(|info| info.client_info.name.clone());
        let call = self.call(
            &request.name,
            request.arguments.unwrap_or_default(),
            client.as_deref(),
        );
        // No call waits without end. The database has its own, shorter limits; this one
        // is for whatever they do not cover. Dropping the call closes its transaction.
        let result = match tokio::time::timeout(CALL_TIMEOUT, call).await {
            Ok(result) => result,
            Err(_) => Err(jennydb_store::error::busy(format_args!(
                "{} did not finish within {} seconds",
                shorten(&request.name, 64),
                CALL_TIMEOUT.as_secs()
            ))),
        };
        Ok(envelope(result).into())
    }
}

// ---------------------------------------------------------------------------------------
// Standard input and output
//
// Between the client and the MCP library sits a filter that reads each request line
// first. The library drops a line it cannot parse without answering, and answers some
// malformed tool calls with a protocol error; a model would then wait, or see an error
// without a hint. The filter answers those itself, as tool results where it can.
// ---------------------------------------------------------------------------------------

/// What to do with one line from the client.
#[derive(Debug, PartialEq)]
enum Verdict {
    /// Hand it to the MCP library.
    Forward,
    /// Answer with this line instead.
    Reply(Vec<u8>),
}

/// A tool result carrying an error envelope, for the request with this id.
fn tool_error_reply(id: &str, e: &Error) -> Vec<u8> {
    let envelope = json!({ "ok": false, "error": crate::error_json(e) });
    let result = json!({
        "content": [{ "type": "text", "text": envelope.to_string() }],
        "structuredContent": envelope,
        "isError": true,
    });
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}\n").into_bytes()
}

fn protocol_error_reply(id: &str, code: i32, message: &str) -> Vec<u8> {
    let error = json!({ "code": code, "message": message });
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{error}}}\n").into_bytes()
}

/// The JSON text of a request id (a number or a plain string) written at `at`, if the
/// bytes there are `"id": <id>` followed by `,` or `}`; and what follows the id.
fn id_at(text: &[u8], at: usize) -> Option<(String, &[u8])> {
    let rest = text.get(at..)?.strip_prefix(b"\"id\"")?;
    let skip =
        |bytes: &[u8]| -> usize { bytes.iter().take_while(|b| b.is_ascii_whitespace()).count() };
    let rest = &rest[skip(rest)..];
    let rest = rest.strip_prefix(b":")?;
    let rest = &rest[skip(rest)..];
    let length = match rest.first()? {
        b'"' => {
            let inner = rest[1..]
                .iter()
                .take_while(|b| **b != b'"' && **b != b'\\' && **b >= 0x20)
                .count();
            (rest.get(1 + inner) == Some(&b'"')).then_some(inner + 2)?
        }
        b'-' | b'0'..=b'9' => {
            let digits = rest[1..].iter().take_while(|b| b.is_ascii_digit()).count();
            (rest[0] != b'-' || digits > 0).then_some(1 + digits)?
        }
        _ => return None,
    };
    if length > 200 {
        return None;
    }
    let after = &rest[length..];
    let after = &after[skip(after)..];
    matches!(after.first(), Some(b',' | b'}'))
        .then(|| (String::from_utf8_lossy(&rest[..length]).into_owned(), after))
}

/// Finds the request id and whether the request is a tool call in a line that could
/// not be parsed, by looking where JSON-RPC clients write them: before `params`, or as
/// the last thing in the line.
fn sniff(line: &[u8]) -> (Option<String>, bool) {
    const WINDOW: usize = 8192;
    let find = |haystack: &[u8], needle: &[u8]| -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    };
    let head = &line[..line.len().min(WINDOW)];
    let head = &head[..find(head, b"\"params\"").unwrap_or(head.len())];
    let tail = &line[line.len().saturating_sub(256)..];
    let mut id = None;
    let mut from = 0;
    while id.is_none()
        && let Some(found) = find(&head[from..], b"\"id\"")
    {
        id = id_at(head, from + found).map(|(id, _)| id);
        from += found + 4;
    }
    if id.is_none() {
        // At the end, only an id that closes the request counts: `"id": 7}` and then
        // nothing. Anything earlier may be part of the arguments.
        let mut from = 0;
        while let Some(found) = find(&tail[from..], b"\"id\"") {
            if let Some((candidate, after)) = id_at(tail, from + found)
                && after.first() == Some(&b'}')
                && after[1..].iter().all(u8::is_ascii_whitespace)
            {
                id = Some(candidate);
            }
            from += found + 4;
        }
    }
    let is_call =
        find(head, b"\"tools/call\"").is_some() || find(tail, b"\"tools/call\"").is_some();
    (id, is_call)
}

fn field<'a>(object: &'a Json, key: &str) -> Option<&'a Json> {
    match object {
        Json::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

/// Decides what to do with one line. `oversized`: the line was longer than the limit
/// and only its beginning is in `line`.
fn inspect(line: &[u8], oversized: bool) -> Verdict {
    if oversized {
        return match sniff(line) {
            (Some(id), true) => Verdict::Reply(tool_error_reply(
                &id,
                &too_large(format_args!(
                    "The request is longer than {MAX_LINE_BYTES} bytes"
                )),
            )),
            (Some(id), false) => Verdict::Reply(protocol_error_reply(
                &id,
                -32600,
                "The request is too long.",
            )),
            // Nothing to answer to.
            (None, _) => Verdict::Reply(Vec::new()),
        };
    }
    // The strict parser of the format: it refuses what would not survive being stored
    // (numbers a double cannot hold exactly, duplicate keys, too much nesting), which
    // the MCP library would accept and silently change.
    let parsed = match jennydb_core::json::parse(line) {
        Ok(parsed) => parsed,
        Err(problem) => {
            return match sniff(line) {
                (Some(id), true) => {
                    let hint = match problem {
                        jennydb_core::json::JsonError::InexactNumber => {
                            "Store large or exact numbers as strings."
                        }
                        _ => {
                            "Send valid JSON: finite numbers, valid Unicode text, no duplicate keys, at most 100 levels of nesting."
                        }
                    };
                    let error = Error::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "Invalid argument 'arguments': the request is not acceptable JSON ({problem})."
                        ),
                        format!("Field arguments: {problem}. {hint}"),
                    );
                    Verdict::Reply(tool_error_reply(&id, &error))
                }
                // Not a tool call, or nothing to answer to: the library decides.
                _ => Verdict::Forward,
            };
        }
    };
    if field(&parsed, "method") != Some(&Json::String("tools/call".to_owned())) {
        return Verdict::Forward;
    }
    let id = match field(&parsed, "id") {
        Some(Json::String(text)) => Value::String(text.clone()).to_string(),
        Some(Json::Number(n)) if n.fract() == 0.0 && n.abs() < 9.0e15 => format!("{}", *n as i64),
        // A notification, or an id that is not ours to interpret.
        _ => return Verdict::Forward,
    };
    let params = field(&parsed, "params");
    let problem = match params.and_then(|p| field(p, "name")) {
        Some(Json::String(_)) => match params.and_then(|p| field(p, "arguments")) {
            None | Some(Json::Null | Json::Object(_)) => None,
            Some(_) => Some(bad("arguments", "must be a JSON object")),
        },
        _ => Some(bad("name", "must be the name of a tool")),
    };
    match problem {
        Some(error) => Verdict::Reply(tool_error_reply(&id, &error)),
        None => Verdict::Forward,
    }
}

/// Reads one line of at most `max` bytes (without its newline). A longer line is read
/// to its end and discarded; what is returned then is its beginning, and `true`.
async fn read_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<Option<(Vec<u8>, bool)>> {
    use tokio::io::AsyncBufReadExt;
    const KEPT: usize = 16 * 1024;
    let mut line = Vec::new();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok((total > 0).then_some((line, total > max)));
        }
        let (chunk, done) = match available.iter().position(|b| *b == b'\n') {
            Some(at) => (&available[..at], Some(at + 1)),
            None => (available, None),
        };
        total += chunk.len();
        if total <= max {
            line.extend_from_slice(chunk);
        } else if line.len() > KEPT {
            line.truncate(KEPT);
        }
        let used = done.unwrap_or(chunk.len());
        reader.consume(used);
        if done.is_some() {
            return Ok(Some((line, total > max)));
        }
    }
}

/// Serves MCP on standard input and output until the client closes them.
pub async fn serve(settings: Settings) -> Result<(), Error> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let failed = |e: &dyn std::fmt::Display| {
        Error::new(
            ErrorCode::Internal,
            format!("The MCP server stopped: {e}."),
            "Start `jennydb mcp` from an MCP client; it speaks MCP on standard input and output.",
        )
    };
    // client -> filter -> library, and library -> writer <- filter. One task writes
    // standard output, a whole line at a time, so answers never interleave.
    let (mut to_library, library_in) = tokio::io::duplex(1 << 20);
    let (library_out, from_library) = tokio::io::duplex(1 << 20);
    let (lines, mut outgoing) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = outgoing.recv().await {
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let answers = lines.clone();
    let forward = tokio::spawn(async move {
        let mut reader = BufReader::new(from_library);
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if answers.send(line).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    let filter = tokio::spawn(async move {
        let mut stdin = BufReader::with_capacity(1 << 16, tokio::io::stdin());
        // SPEC 9.4 allows 16 MiB of content in one jennydb_put. As JSON on one line
        // that can be several times as long (escapes, base64).
        while let Ok(Some((mut line, oversized))) = read_line(&mut stdin, MAX_LINE_BYTES).await {
            match inspect(&line, oversized) {
                Verdict::Forward => {
                    line.push(b'\n');
                    if to_library.write_all(&line).await.is_err() {
                        break;
                    }
                }
                Verdict::Reply(reply) => {
                    if !reply.is_empty() && lines.send(reply).await.is_err() {
                        break;
                    }
                }
            }
        }
        // The client closed standard input: so does the library's.
        let _ = to_library.shutdown().await;
    });

    let transport = AsyncRwTransport::new_server(library_in, library_out)
        .with_max_line_length(MAX_LINE_BYTES + 1);
    let served = async {
        let running = Server::new(settings)
            .serve(transport)
            .await
            .map_err(|e| failed(&e))?;
        running.waiting().await.map_err(|e| failed(&e))?;
        Ok::<(), Error>(())
    }
    .await;
    // The library is done and has dropped its end: let what it wrote reach the client.
    filter.abort();
    let _ = forward.await;
    let _ = writer.await;
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twelve_tools_with_described_fields() {
        let tools = tools();
        assert_eq!(tools.len(), 12);
        for tool in &tools {
            assert!(tool.name.starts_with("jennydb_"));
            assert_eq!(
                tool.input_schema.get("type"),
                Some(&json!("object")),
                "{}",
                tool.name
            );
            let properties = tool.input_schema["properties"].as_object().unwrap();
            for (field, schema) in properties {
                assert!(
                    schema["description"]
                        .as_str()
                        .is_some_and(|d| !d.is_empty()),
                    "{}.{field} has no description",
                    tool.name
                );
            }
            let text = Value::Object((*tool.input_schema).clone()).to_string();
            assert!(!text.contains("$ref"), "{} uses $ref", tool.name);
            assert!(!text.contains("\"null\""), "{} has a null type", tool.name);
        }
        let put = tools.iter().find(|t| t.name == "jennydb_put").unwrap();
        let node = &put.input_schema["properties"]["nodes"]["items"]["properties"];
        for (field, schema) in node.as_object().unwrap() {
            assert!(
                schema["description"]
                    .as_str()
                    .is_some_and(|d| !d.is_empty()),
                "nodes[].{field} has no description"
            );
        }
    }

    #[test]
    fn instructions_are_short() {
        // SPEC section 2: the workflow in ten lines or fewer.
        assert!(INSTRUCTIONS.lines().count() <= 10);
        assert!(INSTRUCTIONS.starts_with("JennyDB stores your work"));
        assert!(INSTRUCTIONS.ends_with("follow error.hint."));
    }

    #[test]
    fn names_for_branches() {
        assert_eq!(segment("Claude Code"), "Claude-Code");
        assert_eq!(segment("  a//b  "), "a-b");
        assert_eq!(segment("lemma 42!"), "lemma-42");
        assert_eq!(segment("///"), "");
        let who = Identity {
            agent: "a17".to_owned(),
            model: None,
            session: None,
        };
        assert_eq!(
            Server::branch_name(&who, Some("lemma 42")).unwrap(),
            "agents/a17/lemma-42"
        );
        let dated = Server::branch_name(&who, None).unwrap();
        let date = dated.strip_prefix("agents/a17/").unwrap();
        assert!(date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(
            Server::branch_name(&who, Some("??")).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn agent_from_the_client_name() {
        let server = Server::new(Settings {
            url: None,
            agent: None,
            model: None,
            config: None,
        });
        let agent = server.identity(Some("Claude Code")).agent;
        let (name, suffix) = agent.rsplit_once('-').unwrap();
        assert_eq!(name, "claude-code");
        assert_eq!(suffix.len(), 6);
        // Decided once.
        assert_eq!(server.identity(Some("other")).agent, agent);

        let named = Server::new(Settings {
            url: None,
            agent: Some("a17".to_owned()),
            model: None,
            config: None,
        });
        assert_eq!(named.identity(Some("Claude Code")).agent, "a17");
    }

    fn reply_of(line: &str) -> Value {
        match inspect(line.as_bytes(), false) {
            Verdict::Reply(reply) => serde_json::from_slice(&reply).expect("the reply is JSON"),
            Verdict::Forward => panic!("forwarded: {line}"),
        }
    }

    #[test]
    fn well_formed_requests_go_to_the_library() {
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"jennydb_status"}}"#,
            r#"{"jsonrpc":"2.0","id":"a-1","method":"tools/call","params":{"name":"jennydb_put","arguments":{"nodes":[{"kind":"x","content":{"n":0.5,"id":7}}]}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"x","arguments":null}}"#,
            // Not a tool call: whatever is wrong with it is the library's to answer.
            r#"{"jsonrpc":"2.0","id":5,"method":"ping","params":{"n":1e999}}"#,
            "",
            "not json",
        ] {
            assert_eq!(inspect(line.as_bytes(), false), Verdict::Forward, "{line}");
        }
    }

    #[test]
    fn tool_calls_the_library_would_not_answer_are_answered() {
        let deep = format!(
            r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{"name":"jennydb_put","arguments":{{"nodes":[{{"kind":"x","content":{}{}}}]}}}}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        let cases: [(&str, &str, &str); 7] = [
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"jennydb_put","arguments":{"nodes":[{"kind":"x","content":{"p":170141183460469231731687303715884105727}}]}}}"#,
                "1",
                "as strings",
            ),
            (
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"jennydb_query","arguments":{"limit":1e999}}}"#,
                "2",
                "as strings",
            ),
            (
                r#"{"jsonrpc":"2.0","id":"s","method":"tools/call","params":{"name":"jennydb_put","arguments":{"nodes":[{"kind":"x","content":"\ud800"}]}}}"#,
                "\"s\"",
                "valid JSON",
            ),
            (&deep, "9", "valid JSON"),
            (
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"jennydb_status","arguments":[1,2]}}"#,
                "4",
                "Field arguments",
            ),
            (
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"arguments":{}}}"#,
                "5",
                "Field name",
            ),
            // The id at the end, as some clients write it.
            (
                r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"x","arguments":{"id":3,"n":1e999}},"id":6}"#,
                "6",
                "as strings",
            ),
        ];
        for (line, id, hint) in cases {
            let reply = reply_of(line);
            assert_eq!(reply["id"].to_string(), id, "{line}");
            let envelope = &reply["result"]["structuredContent"];
            assert_eq!(reply["result"]["isError"], true);
            assert_eq!(envelope["ok"], false);
            assert_eq!(envelope["error"]["code"], "INVALID_ARGUMENT", "{line}");
            assert!(
                envelope["error"]["hint"].as_str().unwrap().contains(hint),
                "{line}: {envelope}"
            );
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert_eq!(&serde_json::from_str::<Value>(text).unwrap(), envelope);
        }
        // Invalid UTF-8.
        let mut line = br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"x","arguments":{"a":""#.to_vec();
        line.extend_from_slice(&[0xff, 0xfe]);
        line.extend_from_slice(br#""}}}"#);
        assert!(matches!(inspect(&line, false), Verdict::Reply(r) if !r.is_empty()));
        // Too long: answered if it can be, never forwarded.
        let start = br#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"jennydb_put","arguments":{"nodes":[{"kind":"x","content":"aaaa"#;
        let Verdict::Reply(reply) = inspect(start, true) else {
            panic!("forwarded");
        };
        let reply: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(
            reply["result"]["structuredContent"]["error"]["code"],
            "PAYLOAD_TOO_LARGE"
        );
        assert_eq!(
            inspect(b"garbage without an id", true),
            Verdict::Reply(Vec::new())
        );
    }

    #[test]
    fn request_ids_are_found_in_broken_lines() {
        assert_eq!(
            sniff(br#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"#),
            (Some("12".into()), true)
        );
        assert_eq!(
            sniff(br#"{"id" : "abc" , "method":"tools/list""#),
            (Some("\"abc\"".into()), false)
        );
        assert_eq!(sniff(br#"{"id":-3}"#), (Some("-3".into()), false));
        // An "id" inside the arguments is not the request's.
        assert_eq!(
            sniff(br#"{"method":"tools/call","params":{"arguments":{"id":5,"x":"#),
            (None, true)
        );
        for not_an_id in [
            &br#"{"id":{"a":1}}"#[..],
            br#"{"id":"a"b"}"#,
            br#"{"id":1.5}"#,
            br#"{"id":-}"#,
            br#"{"id":12"#,
            br#"{"idx":1}"#,
        ] {
            assert_eq!(
                sniff(not_an_id).0,
                None,
                "{}",
                String::from_utf8_lossy(not_an_id)
            );
        }
    }

    #[tokio::test]
    async fn lines_are_read_with_a_limit() {
        let input = b"short\n\nexactly-10\nlonger than ten bytes\nlast".to_vec();
        let mut reader = tokio::io::BufReader::with_capacity(4, &input[..]);
        let mut seen = Vec::new();
        while let Some((line, oversized)) = read_line(&mut reader, 10).await.unwrap() {
            seen.push((String::from_utf8(line).unwrap(), oversized));
        }
        assert_eq!(
            seen,
            [
                ("short".to_owned(), false),
                (String::new(), false),
                ("exactly-10".to_owned(), false),
                ("longer tha".to_owned(), true),
                ("last".to_owned(), false),
            ]
        );
    }

    #[test]
    fn errors_are_envelopes() {
        let result = envelope(Err(bad("limit", "must be a number")));
        assert_eq!(result.is_error, Some(true));
        let value = result.structured_content.unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "INVALID_ARGUMENT");
        let ok = envelope(Ok(json!({ "x": 1 })));
        assert_eq!(ok.is_error, Some(false));
        assert_eq!(
            ok.structured_content.unwrap(),
            json!({ "ok": true, "data": { "x": 1 } })
        );
    }
}
