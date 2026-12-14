//! Serde mirror of `buildloom.toml`, before any semantic validation.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawManifest {
    pub workspace: RawWorkspace,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub rules: BTreeMap<String, RawRule>,
    #[serde(default)]
    pub targets: BTreeMap<String, RawTarget>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawWorkspace {
    pub manifest_version: i64,
    pub output_roots: Vec<String>,
    #[serde(default)]
    pub default: Vec<String>,
    #[serde(default)]
    pub pass_env: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawRule {
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Every field is optional here so validation can tell "absent" from
/// "empty" and report misuse precisely (for example action fields on an alias).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawTarget {
    pub command: Option<Vec<String>>,
    pub rule: Option<String>,
    pub inputs: Option<Vec<String>>,
    pub implicit_inputs: Option<Vec<String>>,
    pub outputs: Option<Vec<String>>,
    pub stamp: Option<bool>,
    pub after: Option<Vec<String>>,
    pub env: Option<BTreeMap<String, String>>,
    pub alias: Option<Vec<String>>,
    /// Accepted by the parser only so validation can reject it with a
    /// dedicated message instead of a generic "unknown field".
    pub external_inputs: Option<toml::Value>,
}

impl RawTarget {
    /// Names of the action-only fields that are set, in declaration order.
    pub fn action_fields_present(&self) -> Vec<&'static str> {
        let mut fields = Vec::new();
        if self.command.is_some() {
            fields.push("command");
        }
        if self.rule.is_some() {
            fields.push("rule");
        }
        if self.inputs.is_some() {
            fields.push("inputs");
        }
        if self.implicit_inputs.is_some() {
            fields.push("implicit_inputs");
        }
        if self.outputs.is_some() {
            fields.push("outputs");
        }
        if self.stamp.is_some() {
            fields.push("stamp");
        }
        if self.after.is_some() {
            fields.push("after");
        }
        if self.env.is_some() {
            fields.push("env");
        }
        fields
    }
}
