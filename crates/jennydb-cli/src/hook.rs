//! `jennydb hook`: Claude Code hooks that record who did what, without the agents' help
//! (SPEC A.14).
//!
//! Subagents of one Claude Code session share one `jennydb mcp`, and nothing in their
//! MCP calls tells them apart. Hooks do get told: every hook input carries the session
//! id, and a subagent's also its `agent_id` and `agent_type`. So:
//!
//! - `tag` (PreToolUse, JennyDB tools): fills in the tool's `agent` argument with the
//!   caller's label, so the server knows exactly which agent calls. No database.
//! - `record` (PostToolUse, SubagentStop, Stop): keeps each tool call and each final
//!   report as a fact on the caller's own branch `runs/<label>`.
//!
//! A hook must never get in the way of the agent: whatever goes wrong, these exit 0,
//! print nothing that Claude Code would act on, and say what happened on stderr.

use jennydb_core::{Error, NodeInput, prepare_node};
use jennydb_store::{CommitRequest, Identity, Store};
use serde_json::{Map, Value, json};

/// How much of a tool's input or response is kept, unless `JENNYDB_HOOK_MAX_BYTES`
/// says otherwise.
const DEFAULT_MAX_BYTES: usize = 64 * 1024;
/// The prefix of the branches that `record` writes.
pub const RUNS_PREFIX: &str = "runs/";

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `text` with only ASCII letters, digits and single '-' between them.
fn plain(text: &str, max: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.chars().take(max).collect();
    out.trim_end_matches('-').to_owned()
}

/// Who called, as a name the MCP server accepts for `agent` (SPEC A.8): a subagent is
/// `<agent type>-<agent id>`, the main session `main-<first 12 of the session id>`.
/// Claude Code makes these ids; the model never sees or chooses them.
pub fn label(input: &Value) -> Option<String> {
    if let Some(id) = text(input, "agent_id")
        .map(|id| plain(id, 20))
        .filter(|id| !id.is_empty())
    {
        let kind = text(input, "agent_type").map_or(String::new(), |t| plain(t, 24));
        return Some(if kind.is_empty() {
            id
        } else {
            format!("{kind}-{id}")
        });
    }
    let session: String = text(input, "session_id")?
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    (!session.is_empty()).then(|| format!("main-{session}"))
}

/// Whether a hook's tool is one of JennyDB's MCP tools, like
/// `mcp__jennydb__jennydb_put`. Only those take `agent`; any other tool would refuse
/// an argument it does not know.
fn is_jennydb_tool(name: &str) -> bool {
    name.starts_with("mcp__")
        && name
            .rsplit("__")
            .next()
            .is_some_and(|t| t.starts_with("jennydb_"))
}

/// The PreToolUse answer that sets `agent` on a JennyDB tool call, or `None` to leave
/// the call as it is.
pub fn tag(input: &[u8]) -> Option<Vec<u8>> {
    let input: Value = serde_json::from_slice(input).ok()?;
    if !is_jennydb_tool(text(&input, "tool_name")?) {
        return None;
    }
    let mut arguments = input.get("tool_input")?.as_object()?.clone();
    // The harness knows better than the model who is calling.
    arguments.insert("agent".to_owned(), Value::String(label(&input)?));
    let answer = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": arguments,
        }
    });
    let mut bytes = answer.to_string().into_bytes();
    bytes.push(b'\n');
    Some(bytes)
}

fn max_bytes() -> usize {
    std::env::var("JENNYDB_HOOK_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_MAX_BYTES)
}

/// `value`, or, when its JSON is longer than `max` bytes, the beginning of that JSON
/// and how long it was.
fn clip(value: &Value, max: usize) -> Value {
    let whole = value.to_string();
    if whole.len() <= max {
        return value.clone();
    }
    let mut end = max;
    while !whole.is_char_boundary(end) {
        end -= 1;
    }
    json!({ "clipped": true, "bytes": whole.len(), "head": &whole[..end] })
}

/// What `record` keeps of one hook input: the kind of fact, its content, its attrs,
/// and a key that makes a repeated hook run commit nothing new.
fn fact_of(input: &Value, max: usize) -> Option<(&'static str, Value, Map<String, Value>, String)> {
    let event = text(input, "hook_event_name")?;
    let mut attrs = Map::new();
    attrs.insert("event".to_owned(), json!(event));
    for key in [
        "session_id",
        "agent_id",
        "agent_type",
        "tool_name",
        "tool_use_id",
    ] {
        if let Some(value) = text(input, key) {
            attrs.insert(key.to_owned(), json!(value));
        }
    }
    let once = text(input, "tool_use_id")
        .or_else(|| text(input, "agent_id"))
        .or_else(|| text(input, "session_id"))?;
    match event {
        "PostToolUse" | "PostToolUseFailure" => {
            let mut content = Map::new();
            content.insert("tool".to_owned(), json!(text(input, "tool_name")));
            for key in ["tool_input", "tool_response", "error"] {
                if let Some(value) = input.get(key).filter(|v| !v.is_null()) {
                    content.insert(key.to_owned(), clip(value, max));
                }
            }
            Some((
                "tool_call",
                Value::Object(content),
                attrs,
                format!("hook:{event}:{once}"),
            ))
        }
        "SubagentStop" | "Stop" => {
            let message = input
                .get("last_assistant_message")
                .cloned()
                .unwrap_or(Value::Null);
            let content = json!({ "message": clip(&message, max) });
            // Stop can come more than once in a session: once per turn.
            let turn = text(input, "prompt_id").unwrap_or("");
            Some((
                "agent_report",
                content,
                attrs,
                format!("hook:{event}:{once}:{turn}"),
            ))
        }
        _ => None,
    }
}

/// Keeps what a hook reports as a fact on `runs/<label>`. `base` is the connection's
/// agent name, so that the author reads `<base>.<label>`, as on the MCP side.
pub async fn record(store: &Store, base: &str, input: &[u8]) -> Result<Option<String>, Error> {
    let Ok(input) = serde_json::from_slice::<Value>(input) else {
        return Err(Error::invalid_argument("hook input", "is not JSON"));
    };
    let Some(label) = label(&input) else {
        return Ok(None);
    };
    let Some((kind, content, attrs, key)) = fact_of(&input, max_bytes()) else {
        return Ok(None);
    };
    let branch = format!("{RUNS_PREFIX}{label}");
    // Kept for good: a run record is history, not a working branch.
    store.create_branch(&branch, "main", None).await?;
    let content = content.to_string();
    let attrs = Value::Object(attrs).to_string();
    let node = prepare_node(&NodeInput {
        content: Some(content.as_bytes()),
        content_type: Some("application/json"),
        attrs: Some(&attrs),
        ..NodeInput::new(kind)
    })?;
    store.write_nodes(std::slice::from_ref(&node)).await?;
    let who = Identity {
        agent: format!("{base}.{label}"),
        model: text(&input, "model").map(str::to_owned),
        session: text(&input, "session_id").map(str::to_owned),
    };
    let message = match text(&input, "tool_name") {
        Some(tool) => format!("{kind} {tool}"),
        None => kind.to_owned(),
    };
    store
        .commit(
            &who,
            &CommitRequest {
                branch: &branch,
                adds: &[node.id],
                message: Some(&message),
                idempotency_key: Some(&key),
                ..Default::default()
            },
        )
        .await?;
    Ok(Some(branch))
}

/// For authors named by the hooks, `<agent>.<label>`, the branch with their run,
/// `runs/<label>`, when it exists: what each did on the way to its facts.
pub async fn run_branches(
    store: &Store,
    authors: &[String],
) -> std::collections::HashMap<String, String> {
    let mut found = std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for author in authors {
        let Some((_, label)) = author.rsplit_once('.') else {
            continue;
        };
        if !seen.insert(author.clone()) {
            continue;
        }
        let branch = format!("{RUNS_PREFIX}{label}");
        if store.get_ref(&branch).await.is_ok() {
            found.insert(author.clone(), branch);
        }
    }
    found
}

/// The hooks for `.claude/settings.json`. With `ssh`, every command runs on that host,
/// where JennyDB and the database are: nothing needs to be installed here.
pub fn settings(ssh: Option<&str>, env: &[String]) -> Value {
    let command = |sub: &str| {
        let mut remote = String::new();
        for pair in env {
            remote.push_str(pair);
            remote.push(' ');
        }
        remote.push_str("jennydb hook ");
        remote.push_str(sub);
        match ssh {
            None => remote,
            Some(host) => format!(
                "ssh -T -o BatchMode=yes -o ConnectTimeout=5 {host} '{}'",
                remote.replace('\'', r"'\''")
            ),
        }
    };
    let record = json!([{ "type": "command", "command": command("record"), "async": true }]);
    json!({
        "hooks": {
            "PreToolUse": [{
                "matcher": "mcp__.*jennydb.*",
                "hooks": [{ "type": "command", "command": command("tag") }],
            }],
            "PostToolUse": [{ "matcher": "*", "hooks": record }],
            "PostToolUseFailure": [{ "matcher": "*", "hooks": record }],
            "SubagentStop": [{ "hooks": record }],
            "Stop": [{ "hooks": record }],
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_come_from_the_harness() {
        let sub = json!({ "session_id": "3e2fb876-757c-44c5", "agent_id": "a01fb885c63771bb6", "agent_type": "general-purpose" });
        assert_eq!(label(&sub).unwrap(), "general-purpose-a01fb885c63771bb6");
        let plugin = json!({ "agent_id": "abc", "agent_type": "my-plugin:Reviewer Bot" });
        assert_eq!(label(&plugin).unwrap(), "my-plugin-Reviewer-Bot-abc");
        let main = json!({ "session_id": "3e2fb876-757c-44c5-b024-5d54a04952ae" });
        assert_eq!(label(&main).unwrap(), "main-3e2fb876757c");
        assert_eq!(label(&json!({})), None);
        // Every label is a name the MCP server takes for `agent`.
        for input in [sub, plugin, main] {
            let l = label(&input).unwrap();
            assert!(
                l.len() <= 48 && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "{l}"
            );
        }
    }

    #[test]
    fn only_jennydb_tools_are_tagged() {
        let call = |tool: &str| {
            json!({ "session_id": "s1", "agent_id": "a1", "tool_name": tool, "tool_input": { "key": "k", "agent": "made-up" } })
                .to_string()
        };
        let answer: Value =
            serde_json::from_slice(&tag(call("mcp__jennydb__jennydb_claim").as_bytes()).unwrap())
                .unwrap();
        let input = &answer["hookSpecificOutput"]["updatedInput"];
        assert_eq!(input["agent"], "a1", "the harness wins over the model");
        assert_eq!(input["key"], "k");
        assert_eq!(answer["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert!(
            answer["hookSpecificOutput"]
                .get("permissionDecision")
                .is_none()
        );
        assert!(tag(call("mcp__plugin_x_jennydb__jennydb_put").as_bytes()).is_some());
        for other in ["Bash", "mcp__probe__probe_ping", "mcp__jennydb__other"] {
            assert_eq!(tag(call(other).as_bytes()), None, "{other}");
        }
        assert_eq!(tag(b"not json"), None);
    }

    #[test]
    fn long_values_are_clipped() {
        let long = json!({ "text": "测".repeat(100) });
        let clipped = clip(&long, 50);
        assert_eq!(clipped["clipped"], true);
        assert_eq!(clipped["bytes"], long.to_string().len());
        assert!(clipped["head"].as_str().unwrap().len() <= 50);
        assert_eq!(clip(&long, 10_000), long);
    }

    #[test]
    fn settings_run_here_or_over_ssh() {
        let here = settings(None, &[]);
        assert_eq!(
            here["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "jennydb hook tag"
        );
        assert_eq!(here["hooks"]["PostToolUse"][0]["hooks"][0]["async"], true);
        let there = settings(Some("me@xzgpu2"), &["JENNYDB_AGENT=dagj".to_owned()]);
        assert_eq!(
            there["hooks"]["SubagentStop"][0]["hooks"][0]["command"],
            "ssh -T -o BatchMode=yes -o ConnectTimeout=5 me@xzgpu2 'JENNYDB_AGENT=dagj jennydb hook record'"
        );
    }
}
