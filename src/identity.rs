//! Action identity (ARCHITECTURE.md §7.1): the definition of an action
//! and its key, a BLAKE3 hash over a length-prefixed encoding of that
//! definition.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::manifest::{Action, InputRole};

/// Domain tag of the key encoding. Any change to the encoding must change
/// the tag; golden vectors pin both.
pub const KEY_DOMAIN: &str = "buildloom/action/v1";

/// Everything an action's key covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definition {
    /// The expanded argv, `argv[0]` as written.
    pub argv: Vec<String>,
    /// The full effective environment.
    pub env: BTreeMap<String, String>,
    /// The working directory, relative to the workspace root.
    pub cwd: String,
    /// Declared inputs, sorted by (role, path).
    pub inputs: Vec<DeclaredInput>,
    /// Declared outputs, sorted.
    pub outputs: Vec<String>,
    pub stamp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeclaredInput {
    pub role: String,
    pub path: String,
}

pub fn role_name(role: InputRole) -> &'static str {
    match role {
        InputRole::Explicit => "explicit",
        InputRole::Implicit => "implicit",
    }
}

/// The BLAKE3 key of a [`Definition`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActionKey(pub [u8; 32]);

impl fmt::Display for ActionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for ActionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ActionKey({self})")
    }
}

impl Definition {
    pub fn of(action: &Action, env: &BTreeMap<String, String>) -> Self {
        let mut inputs: Vec<DeclaredInput> = action
            .declared_inputs()
            .map(|(role, path)| DeclaredInput {
                role: role_name(role).to_owned(),
                path: path.to_string(),
            })
            .collect();
        inputs.sort();
        let mut outputs: Vec<String> = action.outputs.iter().map(ToString::to_string).collect();
        outputs.sort();
        Self {
            argv: action.argv.clone(),
            env: env.clone(),
            cwd: ".".to_owned(),
            inputs,
            outputs,
            stamp: action.stamp,
        }
    }

    /// The key: BLAKE3 over the domain tag and every field, each element
    /// prefixed with its length (u64, little-endian) and each list with its
    /// element count.
    pub fn key(&self) -> ActionKey {
        let mut e = Encoder(blake3::Hasher::new());
        e.bytes(KEY_DOMAIN.as_bytes());
        e.field("argv");
        e.count(self.argv.len());
        for arg in &self.argv {
            e.bytes(arg.as_bytes());
        }
        e.field("env");
        e.count(self.env.len());
        for (name, value) in &self.env {
            e.bytes(name.as_bytes());
            e.bytes(value.as_bytes());
        }
        e.field("cwd");
        e.bytes(self.cwd.as_bytes());
        e.field("inputs");
        e.count(self.inputs.len());
        for input in &self.inputs {
            e.bytes(input.role.as_bytes());
            e.bytes(input.path.as_bytes());
        }
        e.field("outputs");
        e.count(self.outputs.len());
        for output in &self.outputs {
            e.bytes(output.as_bytes());
        }
        e.field("stamp");
        e.bytes(&[u8::from(self.stamp)]);
        ActionKey(*e.0.finalize().as_bytes())
    }

    /// What changed from `old` to `self`, for explanations: `argv`,
    /// `env NAME`, `inputs`, `outputs`, `stamp`, `cwd`.
    pub fn diff(&self, old: &Definition) -> Vec<String> {
        let mut changes = Vec::new();
        if self.argv != old.argv {
            changes.push("argv".to_owned());
        }
        let names: std::collections::BTreeSet<&String> =
            self.env.keys().chain(old.env.keys()).collect();
        for name in names {
            match (old.env.get(name), self.env.get(name)) {
                (Some(a), Some(b)) if a == b => {}
                (None, Some(_)) => changes.push(format!("env {name} (added)")),
                (Some(_), None) => changes.push(format!("env {name} (removed)")),
                _ => changes.push(format!("env {name}")),
            }
        }
        if self.cwd != old.cwd {
            changes.push("cwd".to_owned());
        }
        if self.inputs != old.inputs {
            changes.push("inputs".to_owned());
        }
        if self.outputs != old.outputs {
            changes.push("outputs".to_owned());
        }
        if self.stamp != old.stamp {
            changes.push("stamp".to_owned());
        }
        changes
    }
}

struct Encoder(blake3::Hasher);

impl Encoder {
    fn bytes(&mut self, bytes: &[u8]) {
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    fn count(&mut self, n: usize) {
        self.0.update(&(n as u64).to_le_bytes());
    }

    fn field(&mut self, name: &str) {
        self.bytes(name.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Definition {
        Definition {
            argv: vec![
                "cc".into(),
                "-c".into(),
                "a.c".into(),
                "-o".into(),
                "build/a.o".into(),
            ],
            env: [("LC_ALL".to_owned(), "C".to_owned())]
                .into_iter()
                .collect(),
            cwd: ".".into(),
            inputs: vec![
                DeclaredInput {
                    role: "explicit".into(),
                    path: "a.c".into(),
                },
                DeclaredInput {
                    role: "implicit".into(),
                    path: "a.h".into(),
                },
            ],
            outputs: vec!["build/a.o".into()],
            stamp: false,
        }
    }

    // I13: golden vectors pin the key encoding. If one of these changes,
    // the encoding changed: change KEY_DOMAIN as well.
    #[test]
    fn i13_golden_vectors() {
        assert_eq!(
            sample().key().to_string(),
            "0a0e556bcd70ed1e45a81ff845e35563c28f13b4a3b095f32ab8b260e4923cfb"
        );
        let empty = Definition {
            argv: vec!["true".into()],
            env: BTreeMap::new(),
            cwd: ".".into(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            stamp: true,
        };
        assert_eq!(
            empty.key().to_string(),
            "4b23a20957d2b60a5a8ea3f37cce5618f24f9d13cf45a0c9f8a408c56cc684a1"
        );
    }

    /// The encoding written out by hand from the specification, for the
    /// second golden vector.
    #[test]
    fn i13_encoding_matches_the_specification() {
        fn lp(out: &mut Vec<u8>, bytes: &[u8]) {
            out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        let mut bytes = Vec::new();
        lp(&mut bytes, b"buildloom/action/v1");
        lp(&mut bytes, b"argv");
        bytes.extend_from_slice(&1u64.to_le_bytes());
        lp(&mut bytes, b"true");
        lp(&mut bytes, b"env");
        bytes.extend_from_slice(&0u64.to_le_bytes());
        lp(&mut bytes, b"cwd");
        lp(&mut bytes, b".");
        lp(&mut bytes, b"inputs");
        bytes.extend_from_slice(&0u64.to_le_bytes());
        lp(&mut bytes, b"outputs");
        bytes.extend_from_slice(&0u64.to_le_bytes());
        lp(&mut bytes, b"stamp");
        lp(&mut bytes, &[1]);
        let expected = blake3::hash(&bytes);
        let definition = Definition {
            argv: vec!["true".into()],
            env: BTreeMap::new(),
            cwd: ".".into(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            stamp: true,
        };
        assert_eq!(definition.key().0, *expected.as_bytes());
    }

    #[test]
    fn length_prefixes_prevent_ambiguity() {
        let mut a = sample();
        a.argv = vec!["ab".into(), "c".into()];
        let mut b = sample();
        b.argv = vec!["a".into(), "bc".into()];
        assert_ne!(a.key(), b.key());
        let mut c = sample();
        c.env = [("A".to_owned(), "BC".to_owned())].into_iter().collect();
        let mut d = sample();
        d.env = [("AB".to_owned(), "C".to_owned())].into_iter().collect();
        assert_ne!(c.key(), d.key());
    }

    #[test]
    fn every_field_is_covered() {
        let base = sample();
        let mut variants = Vec::new();
        let mut v = base.clone();
        v.argv[0] = "gcc".into();
        variants.push(v);
        let mut v = base.clone();
        v.env.insert("X".into(), "1".into());
        variants.push(v);
        let mut v = base.clone();
        v.cwd = "sub".into();
        variants.push(v);
        let mut v = base.clone();
        v.inputs[1].role = "explicit".into();
        variants.push(v);
        let mut v = base.clone();
        v.outputs.push("build/b.o".into());
        variants.push(v);
        let mut v = base.clone();
        v.stamp = true;
        variants.push(v);
        for v in variants {
            assert_ne!(v.key(), base.key(), "{v:?}");
        }
    }

    #[test]
    fn diff_names_what_changed() {
        let old = sample();
        let mut new = sample();
        new.env.insert("LC_ALL".into(), "en_US".into());
        new.env.insert("PATH".into(), "/bin".into());
        new.stamp = true;
        assert_eq!(new.diff(&old), ["env LC_ALL", "env PATH (added)", "stamp"]);
        assert!(old.diff(&old).is_empty());
    }

    #[test]
    fn definition_round_trips_through_json() {
        let text = serde_json::to_string(&sample()).unwrap();
        assert_eq!(serde_json::from_str::<Definition>(&text).unwrap(), sample());
    }
}
