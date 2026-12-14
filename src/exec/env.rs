//! The environment an action runs with.

use std::collections::BTreeMap;

use crate::manifest::{Action, Manifest};

/// The effective environment of `action`: variables listed in `pass_env`
/// that are set in BuildLoom's own environment, then `[env]`, then the
/// target's `env`. Validation guarantees the three sources never define
/// the same name, so the order only matters for readability. Nothing else
/// is inherited.
pub fn effective_env(
    manifest: &Manifest,
    action: &Action,
    lookup: impl Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for name in &manifest.pass_env {
        if let Some(value) = lookup(name) {
            env.insert(name.clone(), value);
        }
    }
    env.extend(manifest.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env.extend(action.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env
}

/// Reads a variable from BuildLoom's environment, ignoring values that are
/// not valid UTF-8 (they could not be represented in the manifest model).
pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ActionId, Target};

    #[test]
    fn combines_pass_env_workspace_and_target_env() {
        let manifest = crate::manifest::parse(
            r#"
[workspace]
manifest_version = 1
output_roots = ["out"]
pass_env = ["HOME", "UNSET_VAR"]

[env]
LC_ALL = "C"

[targets.a]
command = ["true"]
outputs = []
env = { CFLAGS = "-O2" }
"#,
        )
        .unwrap();
        let Some(Target::Action(action)) = manifest.targets.get("a") else {
            panic!()
        };
        assert_eq!(action.id, ActionId::new("a"));
        let env = effective_env(&manifest, action, |name| {
            (name == "HOME").then(|| "/home/u".to_owned())
        });
        let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            pairs,
            [("CFLAGS", "-O2"), ("HOME", "/home/u"), ("LC_ALL", "C")]
        );
    }
}
