//! The optional configuration file `jennydb.toml` (SPEC 8.4).
//!
//! ```toml
//! [merge]
//! default_policy = "fail"
//! paths = { "plan/" = "lww" }
//!
//! [[merge.gates]]
//! target  = "main"
//! command = "python verify_lean.py"
//! timeout_seconds = 60
//!
//! [gc]
//! grace_hours = 24
//! branch_ttl_days = 7
//! ```

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use jennydb_core::Error;
use jennydb_merge::{CommandGate, GateConfig, Policy};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub merge: MergeSection,
    #[serde(default)]
    pub gc: GcSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeSection {
    pub default_policy: Option<String>,
    #[serde(default)]
    pub paths: BTreeMap<String, String>,
    #[serde(default)]
    pub no_ff: bool,
    #[serde(default)]
    pub gates: Vec<GateSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateSection {
    pub target: Option<String>,
    pub command: String,
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcSection {
    pub grace_hours: Option<f64>,
    pub branch_ttl_days: Option<u32>,
}

fn bad(reason: impl std::fmt::Display) -> Error {
    Error::invalid_argument("config", reason)
}

impl Config {
    /// Reads the file, or returns the defaults when no file was named.
    pub fn load(path: Option<&Path>) -> Result<Config, Error> {
        let Some(path) = path else {
            return Ok(Config::default());
        };
        let text = std::fs::read_to_string(path)
            .map_err(|e| bad(format_args!("cannot read {} ({e})", path.display())))?;
        toml::from_str(&text).map_err(|e| {
            bad(format_args!(
                "{} is not valid: {}",
                path.display(),
                e.message()
            ))
        })
    }

    /// The merge policy of the `[merge]` section.
    pub fn policy(&self) -> Result<Policy, Error> {
        let mut object = serde_json::Map::new();
        if let Some(default) = &self.merge.default_policy {
            object.insert("default".into(), default.clone().into());
        }
        object.insert("no_ff".into(), self.merge.no_ff.into());
        let paths: serde_json::Map<String, serde_json::Value> = self
            .merge
            .paths
            .iter()
            .map(|(k, v)| (k.clone(), v.clone().into()))
            .collect();
        object.insert("paths".into(), paths.into());
        Policy::from_json(&serde_json::Value::Object(object).to_string())
            .map_err(|e| bad(format_args!("[merge] {}", e.message)))
    }

    /// The gates of the `[[merge.gates]]` entries.
    pub fn gates(&self) -> Result<Vec<GateConfig>, Error> {
        self.merge
            .gates
            .iter()
            .map(|g| {
                let gate = CommandGate::new(&g.command, g.timeout_seconds.map(Duration::from_secs))
                    .map_err(bad)?;
                Ok(GateConfig {
                    target: g.target.clone(),
                    gate,
                })
            })
            .collect()
    }

    pub fn grace(&self) -> Option<Duration> {
        self.gc
            .grace_hours
            .filter(|h| h.is_finite() && *h >= 0.0)
            .map(|h| Duration::from_secs_f64(h * 3600.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jennydb_merge::Rule;

    #[test]
    fn the_example_from_the_spec_parses() {
        let config: Config = toml::from_str(
            r#"
            [merge]
            default_policy = "fail"
            paths = { "plan/" = "lww" }

            [[merge.gates]]
            target  = "main"
            command = "python verify_lean.py"
            timeout_seconds = 60

            [gc]
            grace_hours = 24
            branch_ttl_days = 7
            "#,
        )
        .unwrap();
        let policy = config.policy().unwrap();
        assert_eq!(policy.default, Rule::Fail);
        assert_eq!(policy.rule_for("plan/current"), Rule::Lww);
        let gates = config.gates().unwrap();
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0].target.as_deref(), Some("main"));
        assert_eq!(config.grace(), Some(Duration::from_secs(86400)));
        assert_eq!(config.gc.branch_ttl_days, Some(7));
    }

    #[test]
    fn defaults_and_mistakes() {
        let empty: Config = toml::from_str("").unwrap();
        assert_eq!(empty.policy().unwrap(), Policy::default());
        assert!(empty.gates().unwrap().is_empty());
        assert_eq!(empty.grace(), None);
        // Typos are errors, not silently ignored settings.
        assert!(toml::from_str::<Config>("[merge]\ndefualt_policy = \"lww\"").is_err());
        assert!(toml::from_str::<Config>("[gates]\ncommand = \"x\"").is_err());
        let wrong: Config = toml::from_str("[merge]\ndefault_policy = \"sometimes\"").unwrap();
        assert!(wrong.policy().is_err());
        let unclosed: Config = toml::from_str("[[merge.gates]]\ncommand = \"sh -c 'x\"").unwrap();
        assert!(unclosed.gates().is_err());
    }
}
