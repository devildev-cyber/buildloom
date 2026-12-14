//! Workspace-relative paths and the lexical rules every declared path obeys.
//!
//! Normalization is purely lexical; the filesystem is never consulted here.
//! Symlink and mount handling lives in [`crate::fsops`].

use std::fmt;

/// A normalized path relative to the workspace root.
///
/// Invariants: non-empty, no leading or trailing `/`, no empty, `.` or `..`
/// segments, no backslashes and no control characters. Two values compare
/// equal exactly when their normalized strings are byte-identical.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspacePath(String);

/// Why a declared path was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("absolute paths are not allowed")]
    Absolute,
    #[error("`..` segments are not allowed")]
    ParentSegment,
    #[error("a trailing `/` is not allowed")]
    TrailingSlash,
    #[error("backslashes are not allowed")]
    Backslash,
    #[error("control characters are not allowed (found {0:?})")]
    ControlCharacter(char),
}

impl WorkspacePath {
    /// Parses and normalizes a declared path.
    pub fn parse(raw: &str) -> Result<Self, PathError> {
        if raw.is_empty() {
            return Err(PathError::Empty);
        }
        if let Some(c) = raw.chars().find(|c| c.is_control()) {
            return Err(PathError::ControlCharacter(c));
        }
        if raw.contains('\\') {
            return Err(PathError::Backslash);
        }
        if raw.starts_with('/') {
            return Err(PathError::Absolute);
        }
        if raw.ends_with('/') {
            return Err(PathError::TrailingSlash);
        }
        let mut segments = Vec::new();
        for segment in raw.split('/') {
            match segment {
                "" | "." => {}
                ".." => return Err(PathError::ParentSegment),
                other => segments.push(other),
            }
        }
        if segments.is_empty() {
            return Err(PathError::Empty);
        }
        Ok(Self(segments.join("/")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path's segments, in order.
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &str> + Clone {
        self.0.split('/')
    }

    /// The last segment.
    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// The parent path, or `None` for a single-segment path.
    pub fn parent(&self) -> Option<WorkspacePath> {
        self.0
            .rfind('/')
            .map(|index| WorkspacePath(self.0[..index].to_owned()))
    }

    /// Proper ancestors, nearest first.
    pub fn ancestors(&self) -> impl Iterator<Item = WorkspacePath> + '_ {
        self.0
            .char_indices()
            .rev()
            .filter(|&(_, c)| c == '/')
            .map(|(index, _)| WorkspacePath(self.0[..index].to_owned()))
    }

    /// True if `self` equals `prefix` or lies beneath it (component-wise).
    pub fn starts_with(&self, prefix: &WorkspacePath) -> bool {
        self == prefix || self.is_strictly_under(prefix)
    }

    /// True if `self` lies beneath `ancestor` and is not equal to it.
    pub fn is_strictly_under(&self, ancestor: &WorkspacePath) -> bool {
        self.0.len() > ancestor.0.len()
            && self.0.starts_with(&ancestor.0)
            && self.0.as_bytes()[ancestor.0.len()] == b'/'
    }
}

impl fmt::Display for WorkspacePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for WorkspacePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn p(raw: &str) -> WorkspacePath {
        WorkspacePath::parse(raw).unwrap()
    }

    #[test]
    fn normalizes_empty_and_dot_segments() {
        assert_eq!(p("a/./b").as_str(), "a/b");
        assert_eq!(p("./a//b/.").as_str(), "a/b");
        assert_eq!(p("a").as_str(), "a");
    }

    #[test]
    fn rejects_invalid_paths() {
        assert_eq!(WorkspacePath::parse(""), Err(PathError::Empty));
        assert_eq!(WorkspacePath::parse("."), Err(PathError::Empty));
        assert_eq!(WorkspacePath::parse("./."), Err(PathError::Empty));
        assert_eq!(
            WorkspacePath::parse("/etc/passwd"),
            Err(PathError::Absolute)
        );
        assert_eq!(
            WorkspacePath::parse("a/../b"),
            Err(PathError::ParentSegment)
        );
        assert_eq!(WorkspacePath::parse(".."), Err(PathError::ParentSegment));
        assert_eq!(WorkspacePath::parse("a/"), Err(PathError::TrailingSlash));
        assert_eq!(WorkspacePath::parse("a\\b"), Err(PathError::Backslash));
        assert_eq!(
            WorkspacePath::parse("a\0b"),
            Err(PathError::ControlCharacter('\0'))
        );
        assert_eq!(
            WorkspacePath::parse("a\nb"),
            Err(PathError::ControlCharacter('\n'))
        );
    }

    #[test]
    fn prefix_relations_are_component_wise() {
        assert!(p("build/a").starts_with(&p("build")));
        assert!(p("build").starts_with(&p("build")));
        assert!(!p("build2/a").starts_with(&p("build")));
        assert!(!p("buil").starts_with(&p("build")));
        assert!(p("build/a").is_strictly_under(&p("build")));
        assert!(!p("build").is_strictly_under(&p("build")));
    }

    #[test]
    fn parent_ancestors_and_file_name() {
        let path = p("a/b/c");
        assert_eq!(path.file_name(), "c");
        assert_eq!(path.parent(), Some(p("a/b")));
        assert_eq!(p("a").parent(), None);
        let ancestors: Vec<_> = path.ancestors().map(|a| a.0).collect();
        assert_eq!(ancestors, vec!["a/b", "a"]);
    }

    fn raw_path() -> impl Strategy<Value = String> {
        let segment = prop_oneof![
            Just(String::new()),
            Just(".".to_owned()),
            Just("..".to_owned()),
            "[a-z]{1,3}",
            Just("x y".to_owned()),
            Just("é".to_owned()),
            Just("a.b".to_owned()),
        ];
        (
            any::<bool>(),
            prop::collection::vec(segment, 1..6),
            any::<bool>(),
        )
            .prop_map(|(lead, segments, trail)| {
                let mut s = segments.join("/");
                if lead {
                    s.insert(0, '/');
                }
                if trail {
                    s.push('/');
                }
                s
            })
    }

    proptest! {
        #[test]
        fn parse_never_panics(raw in ".*") {
            let _ = WorkspacePath::parse(&raw);
        }

        #[test]
        fn normalized_paths_are_canonical(raw in raw_path()) {
            if let Ok(path) = WorkspacePath::parse(&raw) {
                let s = path.as_str();
                prop_assert!(!s.starts_with('/'));
                prop_assert!(!s.ends_with('/'));
                for segment in s.split('/') {
                    prop_assert!(!segment.is_empty() && segment != "." && segment != "..");
                }
                // Idempotent.
                prop_assert_eq!(WorkspacePath::parse(s), Ok(path.clone()));
            }
        }

        #[test]
        fn parent_segments_are_always_rejected(raw in raw_path()) {
            let has_parent = raw.split('/').any(|s| s == "..");
            let starts_abs = raw.starts_with('/');
            let ends_slash = raw.ends_with('/') && !raw.is_empty();
            if has_parent && !starts_abs && !ends_slash {
                prop_assert_eq!(WorkspacePath::parse(&raw), Err(PathError::ParentSegment));
            }
            if let Ok(path) = WorkspacePath::parse(&raw) {
                prop_assert!(!path.components().any(|c| c == ".."));
            }
        }

        #[test]
        fn starts_with_matches_component_prefix(a in raw_path(), b in raw_path()) {
            if let (Ok(a), Ok(b)) = (WorkspacePath::parse(&a), WorkspacePath::parse(&b)) {
                let ca: Vec<_> = a.components().collect();
                let cb: Vec<_> = b.components().collect();
                let expected = ca.len() >= cb.len() && ca[..cb.len()] == cb[..];
                prop_assert_eq!(a.starts_with(&b), expected);
            }
        }
    }
}
