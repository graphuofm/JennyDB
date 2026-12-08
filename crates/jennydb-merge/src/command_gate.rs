//! A gate that is an external command (SPEC 6.5).
//!
//! Protocol: every new Node is written to the command's standard input as one line of
//! JSON (the same fields as a Node in MCP output); standard input is then closed. The
//! command answers with one line of JSON on standard output:
//!
//! ```text
//! {"pass": true, "reason": ""}
//! {"pass": false, "reason": "proof does not check", "node": "<id of the offending node>"}
//! ```
//!
//! `node` is optional. A timeout (60 seconds unless configured), a non-zero exit status
//! or an answer that cannot be read all count as a rejection.
//!
//! The command comes from the operator's configuration and is run directly, without a
//! shell: the line is split into words, with single and double quotes for words that
//! contain spaces. Node content only ever reaches the command through standard input.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use jennydb_core::ObjectId;
use jennydb_core::json::{self, Json};
use jennydb_store::NodeInfo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{Gate, Verdict};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// The most that is read of a gate's answer.
const MAX_ANSWER_BYTES: u64 = 64 * 1024;

/// A gate that runs an external command.
#[derive(Debug, Clone)]
pub struct CommandGate {
    name: String,
    words: Vec<String>,
    timeout: Duration,
}

impl CommandGate {
    /// `command` is a command line such as `python verify_lean.py --strict`.
    pub fn new(command: &str, timeout: Option<Duration>) -> Result<CommandGate, String> {
        let words = split_words(command)?;
        if words.is_empty() {
            return Err("the gate command is empty".to_owned());
        }
        Ok(CommandGate {
            name: command.to_owned(),
            words,
            timeout: timeout.unwrap_or(DEFAULT_TIMEOUT),
        })
    }

    async fn run(&self, nodes: &[NodeInfo]) -> Result<Verdict, String> {
        let mut child = tokio::process::Command::new(&self.words[0])
            .args(&self.words[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("the gate command could not be started ({e})"))?;
        let mut input = Vec::new();
        for node in nodes {
            input.extend(node_json(node).to_jcs());
            input.push(b'\n');
        }
        let mut stdin = child
            .stdin
            .take()
            .ok_or("the gate command has no standard input")?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or("the gate command has no standard output")?;
        // Write and read at the same time: a command that answers before reading all of
        // its input must not deadlock against a full pipe.
        let write = async move {
            let _ = stdin.write_all(&input).await;
            let _ = stdin.shutdown().await;
        };
        let read = async move {
            let mut answer = Vec::new();
            let _ = (&mut stdout)
                .take(MAX_ANSWER_BYTES)
                .read_to_end(&mut answer)
                .await;
            answer
        };
        let (_, answer) = tokio::join!(write, read);
        let status = child
            .wait()
            .await
            .map_err(|e| format!("the gate command failed ({e})"))?;
        if !status.success() {
            return Err(format!("the gate command exited with {status}"));
        }
        parse_verdict(&answer)
    }
}

impl Gate for CommandGate {
    fn name(&self) -> &str {
        &self.name
    }

    fn check<'a>(
        &'a self,
        nodes: &'a [NodeInfo],
    ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'a>> {
        Box::pin(async move {
            match tokio::time::timeout(self.timeout, self.run(nodes)).await {
                Ok(Ok(verdict)) => verdict,
                Ok(Err(problem)) => Verdict::reject(problem),
                // Dropping the future kills the command (kill_on_drop).
                Err(_) => Verdict::reject(format!(
                    "the gate timed out after {} seconds",
                    self.timeout.as_secs()
                )),
            }
        })
    }
}

/// One Node as a JSON object, with the fields of a Node in MCP output.
fn node_json(node: &NodeInfo) -> Json {
    let text = |s: &str| Json::String(s.to_owned());
    let opt = |s: Option<String>| s.map_or(Json::Null, Json::String);
    let attrs = json::parse(node.attrs.as_bytes()).unwrap_or(Json::Object(Vec::new()));
    Json::object(vec![
        ("id".to_owned(), text(&node.id.to_hex())),
        ("short_id".to_owned(), text(&node.id.short())),
        ("kind".to_owned(), text(&node.kind)),
        ("content_type".to_owned(), text(&node.content_type)),
        (
            "size".to_owned(),
            node.size.map_or(Json::Null, |n| Json::Number(n as f64)),
        ),
        ("attrs".to_owned(), attrs),
        (
            "derived_from".to_owned(),
            Json::Array(
                node.derived_from
                    .iter()
                    .map(|d| text(&d.to_hex()))
                    .collect(),
            ),
        ),
        (
            "canonical_key".to_owned(),
            opt(node.canonical_key.map(|k| k.to_hex())),
        ),
        ("preview".to_owned(), opt(node.preview.clone())),
        (
            "created_at".to_owned(),
            Json::Number(node.created_at_ms as f64),
        ),
    ])
    .unwrap_or(Json::Null)
}

/// Reads the first line of a gate's answer.
fn parse_verdict(answer: &[u8]) -> Result<Verdict, String> {
    let line = answer.split(|b| *b == b'\n').next().unwrap_or(&[]);
    let bad = || {
        "the gate did not answer with one line of JSON like {\"pass\": true, \"reason\": \"\"}"
            .to_owned()
    };
    let Ok(Json::Object(entries)) = json::parse(line) else {
        return Err(bad());
    };
    let (mut pass, mut reason, mut node) = (None, String::new(), None);
    for (key, value) in entries {
        match (key.as_str(), value) {
            ("pass", Json::Bool(b)) => pass = Some(b),
            ("reason", Json::String(s)) => reason = s,
            ("node", Json::String(s)) => node = ObjectId::from_hex(&s),
            _ => {}
        }
    }
    let pass = pass.ok_or_else(bad)?;
    // The reason is shown to agents: keep it to one short line of printable text.
    let reason: String = reason
        .chars()
        .filter(|c| !c.is_control())
        .take(500)
        .collect();
    let reason = if !pass && reason.is_empty() {
        "no reason given".to_owned()
    } else {
        reason
    };
    Ok(Verdict { pass, reason, node })
}

/// Splits a command line into words. Single and double quotes group; inside double
/// quotes a backslash escapes the next character.
fn split_words(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => current.push(c),
                        None => return Err("the gate command has an unclosed quote".to_owned()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => current.extend(chars.next()),
                        Some(c) => current.push(c),
                        None => return Err("the gate command has an unclosed quote".to_owned()),
                    }
                }
            }
            c => {
                in_word = true;
                current.push(c);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines_are_split_without_a_shell() {
        assert_eq!(
            split_words("python verify_lean.py --strict").unwrap(),
            ["python", "verify_lean.py", "--strict"]
        );
        assert_eq!(
            split_words("  sh -c 'echo \"a b\"; exit 0'  ").unwrap(),
            ["sh", "-c", "echo \"a b\"; exit 0"]
        );
        assert_eq!(
            split_words(r#"run "two words" 'it''s' "q\"q""#).unwrap(),
            ["run", "two words", "its", "q\"q"]
        );
        assert_eq!(split_words("a ''").unwrap(), ["a", ""]);
        assert!(split_words("sh -c 'unclosed").is_err());
        assert!(CommandGate::new("   ", None).is_err());
    }

    #[test]
    fn verdicts() {
        assert_eq!(
            parse_verdict(b"{\"pass\": true, \"reason\": \"\"}\n").unwrap(),
            Verdict::pass()
        );
        let id = "ab".repeat(32);
        let v = parse_verdict(
            format!(
                "{{\"pass\": false, \"reason\": \"bad proof\", \"node\": \"{id}\"}}\nmore output"
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            (v.pass, v.reason.as_str(), v.node),
            (false, "bad proof", ObjectId::from_hex(&id))
        );
        assert_eq!(
            parse_verdict(b"{\"pass\": false}").unwrap().reason,
            "no reason given"
        );
        // Control characters in the reason are dropped, and it is cut to a short line.
        let v =
            parse_verdict(b"{\"pass\": false, \"reason\": \"line1\\nline2\\u001b[31m\"}").unwrap();
        assert_eq!(v.reason, "line1line2[31m");
        for bad in [
            &b""[..],
            b"ok",
            b"[true]",
            b"{\"reason\": \"x\"}",
            b"{\"pass\": \"yes\"}",
        ] {
            assert!(
                parse_verdict(bad).is_err(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn node_lines_have_the_documented_fields() {
        let node = NodeInfo {
            id: ObjectId::from_bytes([1; 32]),
            kind: "lemma".into(),
            content_type: "text/plain".into(),
            size: Some(5),
            attrs: r#"{"verified": true}"#.into(),
            derived_from: vec![ObjectId::from_bytes([2; 32])],
            canonical_key: None,
            preview: Some("hello".into()),
            created_at_ms: 1700000000000,
        };
        let line = String::from_utf8(node_json(&node).to_jcs()).unwrap();
        assert!(!line.contains('\n'));
        assert!(line.contains(r#""attrs":{"verified":true}"#), "{line}");
        assert!(
            line.contains(r#""kind":"lemma""#)
                && line.contains(r#""preview":"hello""#)
                && line.contains(r#""size":5"#)
        );
        assert!(line.contains(&format!(r#""derived_from":["{}"]"#, "02".repeat(32))));
        assert!(
            line.contains(r#""canonical_key":null"#)
                && line.contains(r#""short_id":"010101010101""#)
        );
    }
}
