//! Resolving an action's `argv[0]` to the file that will be executed
//! (ARCHITECTURE.md §7.3), with `execvp` semantics.

use std::path::{Path, PathBuf};

use rustix::fs::{Access, access};

/// The search path used when the action's environment has no `PATH`.
pub const DEFAULT_PATH: &str = "/bin:/usr/bin";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    #[error("{name}: not found in PATH {search}")]
    NotFound { name: String, search: String },
    #[error("{}: not an executable regular file", path.display())]
    NotExecutable { path: PathBuf },
    #[error(
        "{name}: PATH entry {entry:?} is inside the workspace; run workspace tools by their workspace path and declare them as inputs"
    )]
    PathEntryInWorkspace { name: String, entry: String },
    #[error(
        "{argv0}: resolves to {} inside the workspace; use the workspace path and declare it as an input",
        resolved.display()
    )]
    InsideWorkspace { argv0: String, resolved: PathBuf },
    #[error(
        "{argv0}: resolves to {}, which is not valid UTF-8; tool paths are recorded as text",
        resolved.display()
    )]
    NonUtf8Path { argv0: String, resolved: PathBuf },
}

/// A resolved `argv[0]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTool {
    /// The path that is executed.
    pub path: PathBuf,
    /// `path` with every symlink resolved: the file that is fingerprinted.
    pub canonical: PathBuf,
    /// The tool is a workspace file named by its workspace path. It is then
    /// a declared input (V8) and is tracked as one, not as a tool.
    pub in_workspace: bool,
}

/// Resolves `argv0` against the workspace at `root` (canonical).
///
/// - A relative name containing `/` is a workspace path. Validation has
///   made it a declared input, so it is tracked like any other input.
/// - An absolute path is used as written.
/// - A bare name is searched in `path_var` (or [`DEFAULT_PATH`]); the first
///   executable regular file wins.
///
/// Only declared inputs may run from the workspace. An absolute or
/// searched tool that resolves into the workspace (directly or through a
/// symlink) is refused, and so is a search that would look in a workspace
/// directory before finding the tool: empty and relative `PATH` entries
/// (relative to the action's working directory, the root) and absolute
/// entries under the root. Otherwise a generated file could be executed
/// without a dependency on its producer.
pub fn resolve(
    argv0: &str,
    path_var: Option<&str>,
    root: &Path,
) -> Result<ResolvedTool, ToolError> {
    if argv0.contains('/') && !argv0.starts_with('/') {
        let path = root.join(argv0);
        if !is_executable_file(&path) {
            return Err(ToolError::NotExecutable { path });
        }
        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
        return Ok(ResolvedTool {
            path,
            canonical,
            in_workspace: true,
        });
    }
    if argv0.starts_with('/') {
        let path = PathBuf::from(argv0);
        if !is_executable_file(&path) {
            return Err(ToolError::NotExecutable { path });
        }
        return outside_workspace(argv0, path, root);
    }
    let search = path_var.unwrap_or(DEFAULT_PATH);
    for entry in search.split(':') {
        let dir = Path::new(entry);
        if entry.is_empty() || dir.is_relative() || is_under(dir, root) {
            return Err(ToolError::PathEntryInWorkspace {
                name: argv0.to_owned(),
                entry: entry.to_owned(),
            });
        }
        let candidate = dir.join(argv0);
        if is_executable_file(&candidate) {
            return outside_workspace(argv0, candidate, root);
        }
    }
    Err(ToolError::NotFound {
        name: argv0.to_owned(),
        search: search.to_owned(),
    })
}

fn outside_workspace(argv0: &str, path: PathBuf, root: &Path) -> Result<ResolvedTool, ToolError> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
    if is_under(&path, root) || canonical.starts_with(root) {
        return Err(ToolError::InsideWorkspace {
            argv0: argv0.to_owned(),
            resolved: canonical,
        });
    }
    // The canonical path is stored in the record as text: two different
    // non-UTF-8 paths must never be recorded as the same tool.
    if path.to_str().is_none() || canonical.to_str().is_none() {
        return Err(ToolError::NonUtf8Path {
            argv0: argv0.to_owned(),
            resolved: canonical,
        });
    }
    Ok(ResolvedTool {
        path,
        canonical,
        in_workspace: false,
    })
}

/// Lexically or after resolving symlinks, `path` is under `root`.
fn is_under(path: &Path, root: &Path) -> bool {
    path.starts_with(root) || path.canonicalize().is_ok_and(|c| c.starts_with(root))
}

fn is_executable_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file()) && access(path, Access::EXEC_OK).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn executable(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A workspace root and a separate directory for external tools.
    fn dirs() -> (tempfile::TempDir, PathBuf, tempfile::TempDir, PathBuf) {
        let ws = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let bin = tools.path().canonicalize().unwrap();
        (ws, root, tools, bin)
    }

    #[test]
    fn bare_names_search_path_in_order() {
        let (_ws, root, _tools, bin) = dirs();
        executable(&bin.join("a/tool"));
        executable(&bin.join("b/tool"));
        let path = format!("{0}/missing:{0}/a:{0}/b", bin.display());
        let tool = resolve("tool", Some(&path), &root).unwrap();
        assert_eq!(tool.path, bin.join("a/tool"));
        assert!(!tool.in_workspace);
    }

    #[test]
    fn non_executable_and_directories_are_skipped() {
        let (_ws, root, _tools, bin) = dirs();
        std::fs::create_dir_all(bin.join("a/tool")).unwrap();
        std::fs::create_dir_all(bin.join("b")).unwrap();
        std::fs::write(bin.join("b/tool"), "").unwrap();
        executable(&bin.join("c/tool"));
        let path = format!("{0}/a:{0}/b:{0}/c", bin.display());
        assert_eq!(
            resolve("tool", Some(&path), &root).unwrap().path,
            bin.join("c/tool")
        );
    }

    #[test]
    fn default_path_finds_sh() {
        let (_ws, root, _tools, _bin) = dirs();
        let resolved = resolve("sh", None, &root).unwrap();
        assert!(resolved.path.starts_with("/bin") || resolved.path.starts_with("/usr/bin"));
        assert!(resolved.canonical.is_absolute());
    }

    #[test]
    fn workspace_paths_are_not_searched_and_are_marked() {
        let (_ws, root, _tools, _bin) = dirs();
        executable(&root.join("tools/gen"));
        let tool = resolve("tools/gen", Some("/bin"), &root).unwrap();
        assert_eq!(tool.path, root.join("tools/gen"));
        assert!(tool.in_workspace);
        assert!(matches!(
            resolve("tools/missing", None, &root),
            Err(ToolError::NotExecutable { .. })
        ));
        assert_eq!(
            resolve("/bin/sh", None, &root).unwrap().path,
            PathBuf::from("/bin/sh")
        );
    }

    // SC13: searched and absolute tools never run from the workspace.
    #[test]
    fn sc13_path_entries_inside_the_workspace_are_refused() {
        let (_ws, root, _tools, bin) = dirs();
        executable(&root.join("build/bin/tool"));
        executable(&bin.join("tool"));
        let inside = root.join("build/bin").display().to_string();
        for entry in ["", ".", "build/bin", inside.as_str()] {
            let path = format!("{entry}:{}", bin.display());
            assert!(
                matches!(
                    resolve("tool", Some(&path), &root),
                    Err(ToolError::PathEntryInWorkspace { .. })
                ),
                "entry {entry:?}"
            );
        }
        // An entry after the match is never searched, so it is harmless.
        let path = format!("{}:{inside}", bin.display());
        assert_eq!(
            resolve("tool", Some(&path), &root).unwrap().path,
            bin.join("tool")
        );
    }

    #[test]
    fn sc13_absolute_and_symlinked_tools_inside_the_workspace_are_refused() {
        let (_ws, root, _tools, bin) = dirs();
        executable(&root.join("build/bin/tool"));
        let absolute = root.join("build/bin/tool").display().to_string();
        assert!(matches!(
            resolve(&absolute, None, &root),
            Err(ToolError::InsideWorkspace { .. })
        ));
        // An external PATH entry whose tool is a symlink into the workspace.
        std::os::unix::fs::symlink(root.join("build/bin/tool"), bin.join("tool")).unwrap();
        let err = resolve("tool", Some(&bin.display().to_string()), &root).unwrap_err();
        assert!(matches!(err, ToolError::InsideWorkspace { .. }), "{err}");
        // An external PATH entry that is a symlink to a workspace directory.
        std::os::unix::fs::symlink(root.join("build/bin"), bin.join("linked")).unwrap();
        let entry = bin.join("linked").display().to_string();
        assert!(matches!(
            resolve("other", Some(&entry), &root),
            Err(ToolError::PathEntryInWorkspace { .. })
        ));
    }

    #[test]
    fn missing_tool_is_reported_with_search_path() {
        let (_ws, root, _tools, _bin) = dirs();
        let err = resolve("no-such-tool-xyz", Some("/nonexistent"), &root).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no-such-tool-xyz: not found in PATH /nonexistent"
        );
    }

    // The tool row stores the canonical path as text, so a tool reached
    // through a non-UTF-8 path is refused rather than recorded lossily.
    #[test]
    fn is22_non_utf8_canonical_path_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let (_ws, root, _tools, bin) = dirs();
        let odd = bin.join(std::ffi::OsStr::from_bytes(b"dir-\xff"));
        executable(&odd.join("cc"));
        std::os::unix::fs::symlink(odd.join("cc"), bin.join("cc")).unwrap();
        let path = bin.display().to_string();
        assert!(matches!(
            resolve("cc", Some(&path), &root),
            Err(ToolError::NonUtf8Path { .. })
        ));
        let absolute = bin.join("cc");
        assert!(matches!(
            resolve(absolute.to_str().unwrap(), None, &root),
            Err(ToolError::NonUtf8Path { .. })
        ));
    }
}
