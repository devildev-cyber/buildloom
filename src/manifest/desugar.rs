//! Rule template expansion.
//!
//! Rules are pure syntax: a target that uses a rule receives the rule's
//! command with `{inputs}` and `{outputs}` replaced, and nothing after
//! loading ever sees the rule again. Only rule commands are templates; a
//! target's own `command` is taken literally.

use crate::path::WorkspacePath;

const INPUTS: &str = "inputs";
const OUTPUTS: &str = "outputs";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    #[error(
        "argument {index} ({arg:?}): `{{{name}}}` must be a whole argument; it expands to a list"
    )]
    EmbeddedPlaceholder {
        index: usize,
        arg: String,
        name: String,
    },
    #[error(
        "argument {index} ({arg:?}): unknown placeholder `{{{name}}}` (expected `{{inputs}}` or `{{outputs}}`)"
    )]
    UnknownPlaceholder {
        index: usize,
        arg: String,
        name: String,
    },
    #[error(
        "argument {index} ({arg:?}): unmatched `{brace}`; write `{brace}{brace}` for a literal brace"
    )]
    UnmatchedBrace {
        index: usize,
        arg: String,
        brace: char,
    },
}

/// Expands a rule command for one target.
pub fn expand(
    template: &[String],
    inputs: &[WorkspacePath],
    outputs: &[WorkspacePath],
) -> Result<Vec<String>, TemplateError> {
    let mut argv = Vec::with_capacity(template.len());
    for (index, arg) in template.iter().enumerate() {
        match arg.as_str() {
            "{inputs}" => argv.extend(inputs.iter().map(|p| p.as_str().to_owned())),
            "{outputs}" => argv.extend(outputs.iter().map(|p| p.as_str().to_owned())),
            _ => argv.push(unescape(index, arg)?),
        }
    }
    Ok(argv)
}

/// Resolves `{{`/`}}` escapes in an argument that is not a whole placeholder.
fn unescape(index: usize, arg: &str) -> Result<String, TemplateError> {
    let mut out = String::with_capacity(arg.len());
    let mut chars = arg.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let rest: String = chars.clone().collect();
                return Err(match rest.split_once('}') {
                    Some((name, _)) if name == INPUTS || name == OUTPUTS => {
                        TemplateError::EmbeddedPlaceholder {
                            index,
                            arg: arg.to_owned(),
                            name: name.to_owned(),
                        }
                    }
                    Some((name, _))
                        if !name.is_empty()
                            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') =>
                    {
                        TemplateError::UnknownPlaceholder {
                            index,
                            arg: arg.to_owned(),
                            name: name.to_owned(),
                        }
                    }
                    _ => TemplateError::UnmatchedBrace {
                        index,
                        arg: arg.to_owned(),
                        brace: '{',
                    },
                });
            }
            '}' => {
                return Err(TemplateError::UnmatchedBrace {
                    index,
                    arg: arg.to_owned(),
                    brace: '}',
                });
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn paths(items: &[&str]) -> Vec<WorkspacePath> {
        items
            .iter()
            .map(|s| WorkspacePath::parse(s).unwrap())
            .collect()
    }

    #[test]
    fn splices_whole_argument_placeholders() {
        let argv = expand(
            &s(&["cc", "-c", "{inputs}", "-o", "{outputs}"]),
            &paths(&["a.c", "b.c"]),
            &paths(&["build/x.o"]),
        )
        .unwrap();
        assert_eq!(argv, s(&["cc", "-c", "a.c", "b.c", "-o", "build/x.o"]));
    }

    #[test]
    fn empty_lists_splice_to_nothing() {
        let argv = expand(&s(&["touch", "{inputs}", "x"]), &[], &[]).unwrap();
        assert_eq!(argv, s(&["touch", "x"]));
    }

    #[test]
    fn escaped_braces_become_literal() {
        let argv = expand(&s(&["awk", "{{print $1}}"]), &[], &[]).unwrap();
        assert_eq!(argv, s(&["awk", "{print $1}"]));
    }

    #[test]
    fn embedded_placeholder_is_rejected() {
        let err = expand(&s(&["cc", "-o{outputs}"]), &[], &[]).unwrap_err();
        assert!(
            matches!(err, TemplateError::EmbeddedPlaceholder { index: 1, ref name, .. } if name == "outputs")
        );
    }

    #[test]
    fn unknown_placeholder_is_rejected() {
        let err = expand(&s(&["{cflags}"]), &[], &[]).unwrap_err();
        assert!(
            matches!(err, TemplateError::UnknownPlaceholder { ref name, .. } if name == "cflags")
        );
    }

    #[test]
    fn unmatched_braces_are_rejected() {
        assert!(matches!(
            expand(&s(&["awk", "{print"]), &[], &[]).unwrap_err(),
            TemplateError::UnmatchedBrace { brace: '{', .. }
        ));
        assert!(matches!(
            expand(&s(&["x}"]), &[], &[]).unwrap_err(),
            TemplateError::UnmatchedBrace { brace: '}', .. }
        ));
    }
}
