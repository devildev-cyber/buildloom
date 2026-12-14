//! A loaded workspace: its root, validated manifest and action graph.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::graph::{ActionGraph, NodeIx};
use crate::manifest::{
    self, ActionId, Diagnostic, DiagnosticKind, MANIFEST_FILE_NAME, Manifest, ManifestError,
    UnknownTarget,
};

#[derive(Debug)]
pub struct Project {
    root: PathBuf,
    manifest: Manifest,
    graph: ActionGraph,
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot open workspace {path}: {source}")]
    Root { path: PathBuf, source: io::Error },
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{}", InvalidDisplay(.path, .diagnostics))]
    Invalid {
        path: PathBuf,
        diagnostics: Vec<Diagnostic>,
    },
}

struct InvalidDisplay<'a>(&'a Path, &'a [Diagnostic]);

impl fmt::Display for InvalidDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.1.len();
        write!(
            f,
            "{}: {count} problem{} found",
            self.0.display(),
            if count == 1 { "" } else { "s" }
        )?;
        for diagnostic in self.1 {
            write!(f, "\n  {diagnostic}")?;
        }
        Ok(())
    }
}

impl Project {
    /// Loads `<root>/buildloom.toml`. The root is canonicalized once here.
    pub fn load(root: &Path) -> Result<Self, LoadError> {
        let root = root.canonicalize().map_err(|source| LoadError::Root {
            path: root.to_owned(),
            source,
        })?;
        let manifest_path = root.join(MANIFEST_FILE_NAME);
        let text = std::fs::read_to_string(&manifest_path).map_err(|source| LoadError::Read {
            path: manifest_path.clone(),
            source,
        })?;
        Self::from_text(root, &manifest_path, &text)
    }

    /// Builds a project from manifest text; `manifest_path` is used in messages.
    pub fn from_text(root: PathBuf, manifest_path: &Path, text: &str) -> Result<Self, LoadError> {
        let manifest = manifest::parse(text).map_err(|error| match error {
            ManifestError::Parse(message) => LoadError::Parse {
                path: manifest_path.to_owned(),
                message,
            },
            ManifestError::Invalid(diagnostics) => LoadError::Invalid {
                path: manifest_path.to_owned(),
                diagnostics,
            },
        })?;
        let graph = ActionGraph::build(&manifest).map_err(|cycle| LoadError::Invalid {
            path: manifest_path.to_owned(),
            diagnostics: vec![Diagnostic {
                location: format!("targets.{}", cycle.steps[0].from),
                kind: DiagnosticKind::Cycle(cycle.to_string()),
            }],
        })?;
        Ok(Self {
            root,
            manifest,
            graph,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn graph(&self) -> &ActionGraph {
        &self.graph
    }

    /// Resolves target names (or the default selection when `names` is
    /// empty) to graph nodes.
    pub fn select(&self, names: &[String]) -> Result<Vec<NodeIx>, UnknownTarget> {
        let ids = if names.is_empty() {
            self.manifest.default_selection()
        } else {
            self.manifest
                .resolve_targets(names.iter().map(String::as_str))?
        };
        Ok(ids.iter().map(|id| self.node(id)).collect())
    }

    /// The requested actions and all their predecessors, in topological order.
    pub fn closure(&self, names: &[String]) -> Result<Vec<NodeIx>, UnknownTarget> {
        Ok(self.graph.closure(self.select(names)?))
    }

    fn node(&self, id: &ActionId) -> NodeIx {
        self.graph
            .node(id)
            .expect("every manifest action is a graph node")
    }
}
