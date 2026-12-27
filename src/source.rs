//! Source identification, resolution, and script execution unit types.

use crate::error::{KoiError, Result};
use koicore::AstCommand;
use koicore::SourceLocation;
use koicore::parser::{FileInputSource, Parser, TextInputSource};
use std::collections::HashMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Unique identifier for a loaded script source.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SourceId {
    /// Canonical key returned by a [`SourceResolver`] (e.g. normalized file path).
    Named(String),
    /// Monotonic unique ID for direct/anonymous or transient streaming sources.
    Anonymous(u64),
}

impl SourceId {
    /// Return the underlying string key if this is a [`SourceId::Named`].
    pub fn as_str(&self) -> Option<&str> {
        match self {
            SourceId::Named(s) => Some(s.as_str()),
            SourceId::Anonymous(_) => None,
        }
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceId::Named(s) => write!(f, "{}", s),
            SourceId::Anonymous(id) => write!(f, "<anon:{}>", id),
        }
    }
}

/// Target source for `call` or `jump` control-flow transitions.
pub enum SourceTarget {
    /// Target the currently active frame's unit.
    Current,
    /// Logical path or identifier resolved via the runtime's [`SourceResolver`].
    Path(String),
    /// Direct input source bypassing [`SourceResolver`].
    Direct {
        /// Underlying text input source.
        source: Box<dyn TextInputSource + Send>,
        /// Optional display name for diagnostics.
        name: Option<String>,
    },
}

impl SourceTarget {
    /// Wrap any `Send + 'static` [`TextInputSource`] as a direct target.
    pub fn direct<S: TextInputSource + Send + 'static>(source: S) -> Self {
        Self::Direct {
            source: Box::new(source),
            name: None,
        }
    }

    /// Wrap any `Send + 'static` [`TextInputSource`] with an explicit display name.
    pub fn direct_named<S: TextInputSource + Send + 'static>(
        source: S,
        name: impl Into<String>,
    ) -> Self {
        Self::Direct {
            source: Box::new(source),
            name: Some(name.into()),
        }
    }
}

impl From<&str> for SourceTarget {
    fn from(value: &str) -> Self {
        Self::Path(value.to_string())
    }
}

impl From<String> for SourceTarget {
    fn from(value: String) -> Self {
        Self::Path(value)
    }
}

impl From<&Path> for SourceTarget {
    fn from(value: &Path) -> Self {
        Self::Path(value.to_string_lossy().into_owned())
    }
}

impl From<PathBuf> for SourceTarget {
    fn from(value: PathBuf) -> Self {
        Self::Path(value.to_string_lossy().into_owned())
    }
}

/// Entry location within a target script unit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EntryPoint {
    /// Start from the first command (index 0). Works in streaming and cached modes.
    #[default]
    Start,
    /// Start from a specific command index. Requires caching to be enabled.
    Position(usize),
    /// Start from a named label. Requires caching to be enabled.
    Label(String),
}

/// Public read-only snapshot of an execution frame for diagnostics and stack traces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallFrameInfo {
    /// Logical or unit source identifier.
    pub source_id: SourceId,
    /// Human-readable display name.
    pub display_name: String,
    /// Currently executing command index, if any.
    pub position: Option<usize>,
    /// Exact source file/line/column location of the current command, if available.
    pub location: Option<SourceLocation>,
}

impl fmt::Display for CallFrameInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref loc) = self.location {
            write!(
                f,
                "{}:{}:{}",
                self.display_name, loc.start.line, loc.start.column
            )
        } else if let Some(pos) = self.position {
            write!(f, "{}@{}", self.display_name, pos)
        } else {
            write!(f, "{}", self.display_name)
        }
    }
}

/// Serializable snapshot of a single execution frame on the script call stack.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FrameSnapshot {
    /// Canonical source identifier (must be resolvable via [`SourceResolver`]).
    pub source_id: String,
    /// Command index where execution will resume.
    pub next_pos: usize,
}

/// Lightweight, serializable snapshot of an active script call stack for save/load resumption.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ExecutionSnapshot {
    /// Ordered call frames from outermost (index 0) to innermost (top of stack).
    pub frames: Vec<FrameSnapshot>,
}

/// Pluggable two-step source resolver.
pub trait SourceResolver: Send + 'static {
    /// Resolve `target` relative to `current` into a canonical [`SourceId`].
    fn resolve_id(&self, target: &str, current: Option<&SourceId>) -> Result<SourceId>;

    /// Open a [`TextInputSource`] for the given resolved [`SourceId`].
    fn open(&self, id: &SourceId) -> Result<Box<dyn TextInputSource + Send>>;
}

/// Default local filesystem resolver supporting relative paths.
#[derive(Debug, Default, Clone, Copy)]
pub struct FileSourceResolver;

impl FileSourceResolver {
    fn normalize_path(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !matches!(
                        out.components().next_back(),
                        None | Some(Component::RootDir)
                            | Some(Component::Prefix(_))
                            | Some(Component::ParentDir)
                    ) {
                        out.pop();
                    } else if !out.has_root() {
                        out.push(comp);
                    }
                }
                other => out.push(other),
            }
        }
        out
    }
}

impl SourceResolver for FileSourceResolver {
    fn resolve_id(&self, target: &str, current: Option<&SourceId>) -> Result<SourceId> {
        let target_path = Path::new(target);
        let combined = if target_path.is_absolute() {
            target_path.to_path_buf()
        } else if let Some(SourceId::Named(cur)) = current {
            let base = Path::new(cur).parent().unwrap_or_else(|| Path::new(""));
            base.join(target_path)
        } else {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(target_path),
                Err(_) => target_path.to_path_buf(),
            }
        };

        let normalized = match std::fs::canonicalize(&combined) {
            Ok(canon) => canon,
            Err(_) => Self::normalize_path(&combined),
        };

        Ok(SourceId::Named(normalized.to_string_lossy().into_owned()))
    }

    fn open(&self, id: &SourceId) -> Result<Box<dyn TextInputSource + Send>> {
        let path = id.as_str().ok_or_else(|| {
            KoiError::runtime(format!(
                "FileSourceResolver cannot open anonymous source {}",
                id
            ))
        })?;
        let source = FileInputSource::new(path)?;
        Ok(Box::new(source))
    }
}

/// Internal per-source parsing and caching unit.
pub(crate) struct ScriptUnit {
    pub id: SourceId,
    pub resolved_id: Option<SourceId>,
    pub display_name: String,
    pub parser: Option<Parser<Box<dyn TextInputSource + Send>>>,
    pub commands: Vec<AstCommand>,
    pub labels: HashMap<String, usize>,
    pub labels_scanned_up_to: usize,
    pub eof_reached: bool,
    pub persistent: bool,
}

/// Internal execution cursor on the runtime call stack.
#[derive(Debug, Clone)]
pub(crate) struct CallFrame {
    pub unit_id: SourceId,
    pub next_pos: usize,
    pub current_pos: Option<usize>,
    pub current_location: Option<SourceLocation>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use koicore::{LineCol, Span};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_source_id_display_and_as_str() {
        let named = SourceId::Named("chapters/ch1.koi".into());
        assert_eq!(named.as_str(), Some("chapters/ch1.koi"));
        assert_eq!(named.to_string(), "chapters/ch1.koi");

        let anon = SourceId::Anonymous(7);
        assert_eq!(anon.as_str(), None);
        assert_eq!(anon.to_string(), "<anon:7>");
    }

    #[test]
    fn test_file_source_resolver_relative_paths() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let a_path = dir.path().join("a.koi");
        let b_path = sub.join("b.koi");
        let c_path = sub.join("c.koi");
        fs::write(&a_path, "#cmd a\n").unwrap();
        fs::write(&b_path, "#cmd b\n").unwrap();
        fs::write(&c_path, "#cmd c\n").unwrap();

        let resolver = FileSourceResolver;
        let a_id = resolver.resolve_id(a_path.to_str().unwrap(), None).unwrap();
        let b_id = resolver.resolve_id("sub/b.koi", Some(&a_id)).unwrap();
        let c_id = resolver.resolve_id("c.koi", Some(&b_id)).unwrap();
        let back_to_a = resolver.resolve_id("../a.koi", Some(&c_id)).unwrap();

        assert_eq!(back_to_a, a_id);

        let mut src = resolver.open(&c_id).unwrap();
        assert_eq!(src.next_line().unwrap(), Some("#cmd c\n".to_string()));
    }

    #[test]
    fn test_call_frame_info_display() {
        let fallback = CallFrameInfo {
            source_id: SourceId::Named("main.koi".into()),
            display_name: "main.koi".into(),
            position: Some(4),
            location: None,
        };
        assert_eq!(fallback.to_string(), "main.koi@4");

        let with_loc = CallFrameInfo {
            source_id: SourceId::Named("main.koi".into()),
            display_name: "main.koi".into(),
            position: Some(4),
            location: Some(SourceLocation::new(
                "main.koi",
                Span::new(10, 15),
                LineCol::new(12, 3),
                LineCol::new(12, 8),
            )),
        };
        assert_eq!(with_loc.to_string(), "main.koi:12:3");
    }
}
