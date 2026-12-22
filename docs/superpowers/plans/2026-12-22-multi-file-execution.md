# Multi-File Execution & Jump (`koilang-rs`) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Refactor `koilang-rs` from single-file flat execution state into a trampoline-based multi-file runtime supporting `#include`/`#call`/`#return`, cross-file jumps with lazy label probing, pluggable `SourceResolver`, and proc-macro control-flow return support.

**Architecture:** Split `Runtime` state into per-source `ScriptUnit` storage (`HashMap<SourceId, ScriptUnit>`) and an explicit `Vec<CallFrame>` stack driven by a single-level trampoline loop. Unify single-file and cross-file jumps into `DispatchResult::{Jump, Call, Return, Probe}`, and update `#[command_handler]` to pass through `DispatchResult` and `Result<()>`.

**Tech Stack:** Rust (edition 2024), `koicore 0.2.2` (`Box<dyn TextInputSource>` already implements `TextInputSource`), `thiserror`, `syn`/`quote` (`koilang-macros`), `tempfile` (dev-dependency).

## Global Constraints

- Design spec: `docs/superpowers/specs/2026-12-22-multi-file-execution-design.md`.
- Zero changes to `koicore`; use `Parser<Box<dyn TextInputSource>>`.
- No backward-compatibility requirement (pre-stable version).
- Streaming mode (`cache_enabled == false`, default) MUST support `call(target, Start)` and `jump(target, Start)` with $O(\text{call\_depth})$ memory and relative path resolution via `ScriptUnit.resolved_id`.
- Cached mode (`cache_enabled == true`) reuses `Named` units in `Runtime.units` and supports cross-file `EntryPoint::Position` and `EntryPoint::Label` with lazy probing via `label_extractor`.
- `call` and `jump` transitions MUST be atomic: resolve, open, and validate entry before mutating `call_stack`; clean up newly created non-persistent units on failure.
- `env_stack` is orthogonal to `call_stack`; `@start`/`@end` fire once per outermost execution session.
- Test command: `cargo test --manifest-path koilang-rs/Cargo.toml` (or `cargo test` inside `koilang-rs/`).

---

## File Map

| File | Responsibility |
|------|----------------|
| `src/source.rs` *(create)* | `SourceId`, `SourceTarget`, `EntryPoint`, `CallFrameInfo`, `SourceResolver`, `FileSourceResolver`, internal `ScriptUnit` & `CallFrame` |
| `src/error.rs` *(modify)* | Multi-file `KoiError` variants + call-stack trace wrapping; unified `DispatchResult<E>` |
| `src/runtime.rs` *(modify)* | `units` + `call_stack` trampoline loop, atomic `call`/`jump`/`ret`/`probe`, `resolver`, `label_extractor`, `max_call_depth`, dynamic cache switching, `invalidate_source` |
| `src/lib.rs` *(modify)* | Export new `source` types; update doctests/unit tests for unified `DispatchResult` & macro return types |
| `koilang-macros/src/lib.rs` *(modify)* | Detect `()`, `DispatchResult`, and `Result<()>` return types in `#[command_handler]` |
| `tests/multi_file.rs` *(create)* | End-to-end integration tests covering all 5 categories in spec Section 8 |

---

### Task 1: Source & Resolver Primitives (`src/source.rs`)

**Files:**
- Create: `koilang-rs/src/source.rs`
- Modify: `koilang-rs/src/lib.rs:116-140`

**Interfaces:**
- Consumes: `crate::error::{KoiError, Result}`, `koicore::command::Command`, `koicore::parser::{FileInputSource, Parser, TextInputSource}`
- Produces:
  - `pub enum SourceId { Named(String), Anonymous(u64) }` (`as_str(&self) -> Option<&str>`, `Display`)
  - `pub enum SourceTarget { Current, Path(String), Direct { source: Box<dyn TextInputSource>, name: Option<String> } }` (`direct`, `direct_named`, `From<&str>`, `From<String>`, `From<&Path>`, `From<PathBuf>`)
  - `pub enum EntryPoint { Start, Position(usize), Label(String) }` (`Default` = `Start`)
  - `pub struct CallFrameInfo { pub source_id: SourceId, pub display_name: String, pub position: Option<usize> }` (`Display`)
  - `pub trait SourceResolver: Send + 'static { fn resolve_id(&self, target: &str, current: Option<&SourceId>) -> Result<SourceId>; fn open(&self, id: &SourceId) -> Result<Box<dyn TextInputSource>>; }`
  - `pub struct FileSourceResolver;`
  - `pub(crate) struct ScriptUnit { pub id: SourceId, pub resolved_id: Option<SourceId>, pub display_name: String, pub parser: Option<Parser<Box<dyn TextInputSource>>>, pub commands: Vec<Command>, pub labels: HashMap<String, usize>, pub labels_scanned_up_to: usize, pub eof_reached: bool, pub persistent: bool }`
  - `pub(crate) struct CallFrame { pub unit_id: SourceId, pub next_pos: usize, pub current_pos: Option<usize> }`

- [ ] **Step 1: Create `koilang-rs/src/source.rs` with types, `FileSourceResolver`, and unit tests**

```rust
//! Source identification, resolution, and script execution unit types.

use crate::error::{KoiError, Result};
use koicore::command::Command;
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
        source: Box<dyn TextInputSource>,
        /// Optional display name for diagnostics.
        name: Option<String>,
    },
}

impl SourceTarget {
    /// Wrap any `'static` [`TextInputSource`] as a direct target.
    pub fn direct<S: TextInputSource + 'static>(source: S) -> Self {
        Self::Direct {
            source: Box::new(source),
            name: None,
        }
    }

    /// Wrap any `'static` [`TextInputSource`] with an explicit display name.
    pub fn direct_named<S: TextInputSource + 'static>(source: S, name: impl Into<String>) -> Self {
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
}

impl fmt::Display for CallFrameInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.position {
            Some(pos) => write!(f, "{}@{}", self.display_name, pos),
            None => write!(f, "{}", self.display_name),
        }
    }
}

/// Pluggable two-step source resolver.
///
/// Separating `resolve_id` from `open` lets cached units be reused without
/// reopening files on disk.
pub trait SourceResolver: Send + 'static {
    /// Resolve `target` relative to `current` into a canonical [`SourceId`].
    fn resolve_id(&self, target: &str, current: Option<&SourceId>) -> Result<SourceId>;

    /// Open a [`TextInputSource`] for the given resolved [`SourceId`].
    fn open(&self, id: &SourceId) -> Result<Box<dyn TextInputSource>>;
}

/// Default local filesystem resolver supporting relative paths.
#[derive(Debug, Default, Clone, Copy)]
pub struct FileSourceResolver;

impl FileSourceResolver {
    /// Lexically normalize path components (`.`, `..`) without requiring the path to exist yet.
    fn normalize_path(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !matches!(
                        out.components().next_back(),
                        None | Some(Component::RootDir) | Some(Component::Prefix(_)) | Some(Component::ParentDir)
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

    fn open(&self, id: &SourceId) -> Result<Box<dyn TextInputSource>> {
        let path = id.as_str().ok_or_else(|| {
            KoiError::runtime(format!("FileSourceResolver cannot open anonymous source {}", id))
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
    pub parser: Option<Parser<Box<dyn TextInputSource>>>,
    pub commands: Vec<Command>,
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
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let info = CallFrameInfo {
            source_id: SourceId::Named("main.koi".into()),
            display_name: "main.koi".into(),
            position: Some(4),
        };
        assert_eq!(info.to_string(), "main.koi@4");
    }
}
```

- [ ] **Step 2: Export `source` module from `koilang-rs/src/lib.rs`**

In `koilang-rs/src/lib.rs`, add `mod source;` and re-export:
```rust
mod error;
mod handler;
mod runtime;
mod source;
mod writer;

// Public exports
pub use error::{DispatchResult, KoiError, Result};
pub use handler::CommandHandler;
pub use runtime::{Runtime, MiddlewareFn, CommandBuilder};
pub use source::{CallFrameInfo, EntryPoint, FileSourceResolver, SourceId, SourceResolver, SourceTarget};
pub use writer::{Writer, OptionsProxy};
```

- [ ] **Step 3: Run tests to verify Task 1 compiles and passes**

Run: `cargo test --manifest-path koilang-rs/Cargo.toml source::tests`
Expected: PASS (3 tests in `source::tests` pass, all existing tests still pass).

- [ ] **Step 4: Commit Task 1**

```bash
git -C koilang-rs add src/source.rs src/lib.rs
git -C koilang-rs commit -m "feat(runtime): add SourceId, SourceTarget, EntryPoint, and FileSourceResolver"
```

---

### Task 2: Unified `KoiError`/`DispatchResult` & Trampoline `Runtime` (`src/error.rs`, `src/runtime.rs`)

**Files:**
- Modify: `koilang-rs/src/error.rs`
- Modify: `koilang-rs/src/runtime.rs`

**Interfaces:**
- Consumes: Task 1's `src/source.rs` types (`SourceId`, `SourceTarget`, `EntryPoint`, `CallFrameInfo`, `SourceResolver`, `FileSourceResolver`, `ScriptUnit`, `CallFrame`)
- Produces:
  - `KoiError` with variants: `Runtime`, `CommandNotFound`, `Parse`, `Io`, `SourceResolve`, `MaxCallDepthExceeded`, `LabelNotFound`, `CacheRequired`, `PositionOutOfBounds`, `WithTrace`
  - `DispatchResult<E = KoiError>` with variants: `Continue`, `Jump { target, entry }`, `Call { target, entry }`, `Return`, `Probe { strategy, offset, jump }`, `Error(E)`
  - `Runtime` methods: `set_resolver`, `set_label_extractor`, `set_max_call_depth`, `invalidate_source`, `execute_target`, `execute_file`, `execute_str`, `execute_source`, `execute`, `call`, `call_at`, `jump`, `jump_to_position`, `jump_to_label`, `ret`, `scan_and_jump`, `probe_until`, `jump_to_matching`, `register_label`, `current_source`, `current_position`, `call_stack`

- [ ] **Step 1: Update `koilang-rs/src/error.rs` with multi-file errors and unified `DispatchResult`**

```rust
//! Error and control-flow types for KoiLang runtime operations.

use crate::source::{CallFrameInfo, EntryPoint, SourceTarget};
use koicore::command::Command;
use std::fmt;
use std::io;
use thiserror::Error;

/// Format a call stack slice for error messages.
fn format_stack(stack: &[CallFrameInfo]) -> String {
    stack
        .iter()
        .map(|f| f.to_string())
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// Main error type for KoiLang runtime operations.
#[derive(Error, Debug)]
pub enum KoiError {
    /// Runtime error with context.
    #[error("Runtime error: {message}")]
    Runtime {
        /// Error message.
        message: String,
    },

    /// Command not found error.
    #[error("Command '{name}' not found")]
    CommandNotFound {
        /// Command name that was not found.
        name: String,
    },

    /// Parse error from koicore.
    #[error("Parse error: {0}")]
    Parse(#[from] koicore::parser::ParseError),

    /// IO error.
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    /// Source resolution error.
    #[error("Failed to resolve source '{target}': {message}")]
    SourceResolve {
        /// Requested target path or identifier.
        target: String,
        /// Failure reason.
        message: String,
    },

    /// Maximum call depth exceeded (e.g. circular #include).
    #[error("Max call depth ({limit}) exceeded: {}", format_stack(.stack))]
    MaxCallDepthExceeded {
        /// Configured call stack depth limit.
        limit: usize,
        /// Call stack snapshot at the point of overflow.
        stack: Vec<CallFrameInfo>,
    },

    /// Target label not found in unit.
    #[error("Label '{label}' not found in '{source}'")]
    LabelNotFound {
        /// Source display name.
        source: String,
        /// Missing label name.
        label: String,
    },

    /// Operation requires command caching to be enabled.
    #[error("Cache must be enabled for {operation}")]
    CacheRequired {
        /// Name of the operation requiring cache.
        operation: String,
    },

    /// Requested command position is out of bounds.
    #[error("Position {position} out of bounds (available: 0..{len})")]
    PositionOutOfBounds {
        /// Requested command position.
        position: usize,
        /// Number of available commands in the unit.
        len: usize,
    },

    /// Error enriched with the active script call stack.
    #[error("{source} (stack: {})", format_stack(.stack))]
    WithTrace {
        /// Underlying error.
        #[source]
        source: Box<KoiError>,
        /// Script call stack snapshot.
        stack: Vec<CallFrameInfo>,
    },
}

/// Result of command dispatch.
///
/// Represents normal continuation, a unified jump/switch, a nested call,
/// returning from the current frame, local cache probing, or an error.
pub enum DispatchResult<E = KoiError> {
    /// Continue normal execution, advancing to the next command.
    Continue,
    /// Move or switch the current frame to a target source and entry point.
    Jump {
        /// Destination source (`Current`, `Path`, or `Direct`).
        target: SourceTarget,
        /// Destination entry point (`Start`, `Position`, or `Label`).
        entry: EntryPoint,
    },
    /// Push a new frame onto the call stack and execute it until EOF or `Return`.
    Call {
        /// Destination source (`Current`, `Path`, or `Direct`).
        target: SourceTarget,
        /// Destination entry point (`Start`, `Position`, or `Label`).
        entry: EntryPoint,
    },
    /// Return early from the current execution frame.
    Return,
    /// Scan forward in the current unit's cache/parser.
    Probe {
        /// Predicate matching the target command.
        strategy: Box<dyn FnMut(&Command, usize) -> bool>,
        /// Relative offset applied when `jump == true`.
        offset: i32,
        /// If `true`, jump to `matched_pos + offset`; if `false`, only fill cache.
        jump: bool,
    },
    /// An error occurred.
    Error(E),
}

impl<E: fmt::Debug> fmt::Debug for DispatchResult<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Continue => write!(f, "DispatchResult::Continue"),
            Self::Jump { entry, .. } => write!(f, "DispatchResult::Jump({:?})", entry),
            Self::Call { entry, .. } => write!(f, "DispatchResult::Call({:?})", entry),
            Self::Return => write!(f, "DispatchResult::Return"),
            Self::Probe { offset, jump, .. } => {
                write!(f, "DispatchResult::Probe {{ offset: {}, jump: {} }}", offset, jump)
            }
            Self::Error(e) => write!(f, "DispatchResult::Error({:?})", e),
        }
    }
}

impl KoiError {
    /// Create a new runtime error.
    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime {
            message: message.into(),
        }
    }

    /// Create a new command not found error.
    pub fn command_not_found(name: impl Into<String>) -> Self {
        Self::CommandNotFound { name: name.into() }
    }

    /// Create a source resolution error.
    pub fn source_resolve(target: impl Into<String>, message: impl Into<String>) -> Self {
        Self::SourceResolve {
            target: target.into(),
            message: message.into(),
        }
    }

    /// Create a cache-required error.
    pub fn cache_required(operation: impl Into<String>) -> Self {
        Self::CacheRequired {
            operation: operation.into(),
        }
    }

    /// Attach a non-empty script call stack trace unless already attached.
    pub fn with_trace(self, stack: Vec<CallFrameInfo>) -> Self {
        if stack.is_empty() {
            return self;
        }
        match self {
            Self::WithTrace { .. } | Self::MaxCallDepthExceeded { .. } => self,
            other => Self::WithTrace {
                source: Box::new(other),
                stack,
            },
        }
    }

    /// Extract the attached script call stack if present.
    pub fn call_stack(&self) -> Option<&[CallFrameInfo]> {
        match self {
            Self::WithTrace { stack, .. } | Self::MaxCallDepthExceeded { stack, .. } => {
                Some(stack.as_slice())
            }
            _ => None,
        }
    }

    /// Unwrap `WithTrace` to inspect the underlying root error.
    pub fn root_cause(&self) -> &KoiError {
        match self {
            Self::WithTrace { source, .. } => source.root_cause(),
            other => other,
        }
    }
}

/// Result type alias for KoiLang operations.
pub type Result<T> = std::result::Result<T, KoiError>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SourceId;

    #[test]
    fn test_runtime_error() {
        let err = KoiError::runtime("test error");
        assert!(matches!(err, KoiError::Runtime { .. }));
    }

    #[test]
    fn test_command_not_found() {
        let err = KoiError::command_not_found("test_cmd");
        assert!(matches!(err, KoiError::CommandNotFound { name } if name == "test_cmd"));
    }

    #[test]
    fn test_with_trace_wraps_once() {
        let frame = CallFrameInfo {
            source_id: SourceId::Named("a.koi".into()),
            display_name: "a.koi".into(),
            position: Some(2),
        };
        let err = KoiError::command_not_found("foo")
            .with_trace(vec![frame.clone()])
            .with_trace(vec![frame]);
        assert!(matches!(err.root_cause(), KoiError::CommandNotFound { name } if name == "foo"));
        assert_eq!(err.call_stack().unwrap().len(), 1);
        assert!(err.to_string().contains("a.koi@2"));
    }
}
```

- [ ] **Step 2: Rewrite `koilang-rs/src/runtime.rs` with `units`, `call_stack`, and trampoline execution loop**

Key implementation details to write in `koilang-rs/src/runtime.rs`:
1. `Runtime` fields:
   - `env_stack: Vec<Box<dyn CommandHandler>>`
   - `middleware: Vec<Box<MiddlewareFn>>`
   - `parser_config: Option<ParserConfig>`
   - `current_command: Option<Command>`
   - `resolver: Box<dyn SourceResolver>` (default `Box::new(FileSourceResolver)`)
   - `label_extractor: Option<Box<dyn Fn(&Command) -> Option<String> + Send + 'static>>`
   - `cache_enabled: bool` (default `false`)
   - `max_call_depth: usize` (default `64`)
   - `next_anon_id: u64` (starts at `1`)
   - `units: HashMap<SourceId, ScriptUnit>`
   - `call_stack: Vec<CallFrame>`
   - `lifecycle_depth: usize`
2. Configuration & cache methods:
   - `set_resolver(&mut self, resolver: Box<dyn SourceResolver>)`
   - `set_label_extractor<F: Fn(&Command) -> Option<String> + Send + 'static>(&mut self, extractor: F)`
   - `set_max_call_depth(&mut self, depth: usize)`
   - `enable_cache(&mut self)`
   - `disable_cache(&mut self)`:
     - Sets `self.cache_enabled = false`.
     - Collects `active_ids: HashSet<SourceId>` from `self.call_stack`.
     - `self.units.retain(|id, _| active_ids.contains(id))`.
     - For each remaining active unit: `unit.commands.clear(); unit.labels.clear(); unit.labels_scanned_up_to = 0; unit.persistent = false;`.
   - `invalidate_source(&mut self, id: &SourceId)`:
     - Checks if any frame in `self.call_stack` references `id`.
     - If not referenced: `self.units.remove(id);`.
     - If referenced: remove unit from `self.units`, allocate fresh `anon_id = self.alloc_anonymous_id()`, set `unit.id = anon_id.clone(); unit.persistent = false;`, update matching `frame.unit_id = anon_id.clone()`, re-insert under `anon_id`.
3. Inspection methods:
   - `current_source(&self) -> Option<&SourceId>`: looks up top frame's unit, returns `unit.resolved_id.as_ref().unwrap_or(&unit.id)`.
   - `current_position(&self) -> Option<usize>`: returns `self.call_stack.last().and_then(|f| f.current_pos)`.
   - `call_stack(&self) -> Vec<CallFrameInfo>`: maps each `CallFrame` to `CallFrameInfo` using `units[&frame.unit_id]`.
4. Label registration:
   - `register_label(&mut self, label: &str, position: Option<usize>) -> Result<()>`:
     - If `!self.cache_enabled` -> `Err(KoiError::cache_required("registering labels"))`.
     - Gets top frame's `unit_id` and `pos = position.or(frame.current_pos)`.
     - Validates `pos < unit.commands.len()`.
     - If already registered at same pos -> `Ok(())`; if at different pos -> `Err(KoiError::runtime(...))`; else insert.
5. Control-flow helpers (all return `DispatchResult`, taking `&self`):
   - `call(&self, target: impl Into<SourceTarget>) -> DispatchResult` -> `DispatchResult::Call { target: target.into(), entry: EntryPoint::Start }`
   - `call_at(&self, target: impl Into<SourceTarget>, entry: EntryPoint) -> DispatchResult`
   - `jump(&self, target: impl Into<SourceTarget>, entry: EntryPoint) -> DispatchResult`
   - `jump_to_position(&self, position: usize) -> DispatchResult` -> `self.jump(SourceTarget::Current, EntryPoint::Position(position))`
   - `jump_to_label(&self, label: &str) -> DispatchResult` -> `self.jump(SourceTarget::Current, EntryPoint::Label(label.to_string()))`
   - `ret(&self) -> DispatchResult` -> `DispatchResult::Return`
   - `scan_and_jump<F: FnMut(&Command, usize) -> bool + 'static>(&self, strategy: F, offset: i32) -> DispatchResult` -> `DispatchResult::Probe { strategy: Box::new(strategy), offset, jump: true }`
   - `probe_until<F: FnMut(&Command, usize) -> bool + 'static>(&self, strategy: F) -> DispatchResult` -> `DispatchResult::Probe { strategy: Box::new(strategy), offset: 0, jump: false }`
   - `jump_to_matching(&self, start: &str, end: &str, alternative: Option<&str>, offset: i32) -> DispatchResult` -> builds depth-tracking closure and delegates to `self.scan_and_jump(...)`.
6. Internal atomic resolution helpers:
   - `cleanup_unit_if_unused(&mut self, unit_id: &SourceId)`: if unit exists, `!unit.persistent`, and no frame on `self.call_stack` has `frame.unit_id == *unit_id`, remove it from `self.units`.
   - `resolve_target_and_entry(&mut self, target: SourceTarget, entry: &EntryPoint) -> Result<(SourceId, usize)>`:
     - Resolves/loads `(unit_id, newly_created)`.
     - Resolves `entry`:
       - `EntryPoint::Start` => `Ok(0)`
       - `EntryPoint::Position(pos)` => requires `cache_enabled`; fills `unit.commands` up to `pos`; if `pos >= unit.commands.len()` returns `PositionOutOfBounds`.
       - `EntryPoint::Label(label)` => requires `cache_enabled`; checks `unit.labels.get(label)`; if missing and `self.label_extractor` is `Some(ext)`: scans `unit.labels_scanned_up_to..unit.commands.len()`, then pulls from `unit.parser` into `unit.commands`, registering any discovered labels via `unit.labels.entry(found).or_insert(idx)`, until `label` is found or EOF; if still missing returns `LabelNotFound`.
     - If step 2 fails and `newly_created`: calls `self.cleanup_unit_if_unused(&unit_id)` before returning `Err`.
7. Execution entrypoints & trampoline loop:
   - `execute_target(&mut self, target: SourceTarget, entry: EntryPoint) -> Result<()>`:
     - Rejects if `!self.call_stack.is_empty()`.
     - Runs `@start` on outermost session (`lifecycle_depth == 0`), loads initial `(unit_id, start_pos)`, pushes initial `CallFrame { unit_id, next_pos: start_pos, current_pos: None }`, runs `self.trampoline_loop()`, cleans up any remaining frames on error, runs `@end` in reverse order on outermost exit, returns result.
   - `execute_file<P: AsRef<Path>>(&mut self, path: P) -> Result<()>` -> `self.execute_target(SourceTarget::from(path.as_ref()), EntryPoint::Start)`
   - `execute_str(&mut self, source: &str) -> Result<()>` -> `self.execute_source(StringInputSource::new(source))`
   - `execute_source<S: TextInputSource + 'static>(&mut self, source: S) -> Result<()>` -> `self.execute_target(SourceTarget::direct(source), EntryPoint::Start)`
   - `execute<S: TextInputSource + 'static>(&mut self, source: S) -> Result<()>` -> `self.execute_source(source)`
   - `trampoline_loop(&mut self) -> Result<()>`: implements exact Section 4.2 state machine, attaching `self.call_stack()` trace to errors via `err.with_trace(...)`.
   - For `Probe { mut strategy, offset, jump }`:
     - Scans `pos` from `exec_pos + 1` onward across `unit.commands` and `unit.parser`.
     - When `strategy` matches at `pos` and `jump == true`:
       - Computes `target = pos as i64 + offset as i64`.
       - If `target < 0` -> `Err(KoiError::runtime(...))`.
       - `let target = target as usize;`
       - Fills `unit.commands` up to `target` if `target >= unit.commands.len()`.
       - Allows `target <= unit.commands.len()` when `offset > 0 && unit.eof_reached` (so jumping past a final `#endif` cleanly reaches EOF on next iteration); if `target > unit.commands.len()` (or `target == unit.commands.len() && !unit.eof_reached` impossible after fill) returns `PositionOutOfBounds`.
       - Sets `top_frame.next_pos = target`.
     - When `jump == false` (`probe_until`): leaves `top_frame.next_pos` untouched and breaks cleanly on match or EOF.

- [ ] **Step 3: Run `cargo test` to verify all unit and doc tests compile and pass**

Run: `cargo test --manifest-path koilang-rs/Cargo.toml`
Expected: PASS (all existing tests + updated error/runtime tests pass).

- [ ] **Step 4: Commit Task 2**

```bash
git -C koilang-rs add src/error.rs src/runtime.rs
git -C koilang-rs commit -m "feat(runtime): implement trampoline multi-file runtime and unified DispatchResult"
```

---

### Task 3: Proc-Macro Return-Type Support (`koilang-macros/src/lib.rs`)

**Files:**
- Modify: `koilang-rs/koilang-macros/src/lib.rs:390-464`
- Test: `koilang-rs/src/lib.rs` (add macro return-type unit tests)

**Interfaces:**
- Consumes: `koilang::DispatchResult`, `koilang::KoiError`, `koilang::Result`
- Produces: `#[command_handler]` generating match arms supporting method return types `()`, `DispatchResult`, and `Result<()>`

- [ ] **Step 1: Add failing tests in `koilang-rs/src/lib.rs` for `#[command]` methods returning `DispatchResult` and `Result<()>`**

Add to `mod tests` in `koilang-rs/src/lib.rs`:

```rust
    struct MacroFlowEnv {
        log: Arc<Mutex<Vec<String>>>,
    }

    impl MacroFlowEnv {
        fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
            let log = Arc::new(Mutex::new(Vec::new()));
            (Self { log: log.clone() }, log)
        }
    }

    #[command_handler]
    impl MacroFlowEnv {
        #[command]
        fn emit(&mut self, msg: String) {
            self.log.lock().unwrap().push(msg);
        }

        #[command]
        fn stop_here(&mut self, rt: &mut Runtime) -> DispatchResult {
            rt.ret()
        }

        #[command]
        fn fail_with_result(&mut self) -> Result<()> {
            Err(KoiError::runtime("boom"))
        }

        #[command]
        fn ok_with_result(&mut self) -> Result<()> {
            self.log.lock().unwrap().push("ok".to_string());
            Ok(())
        }
    }

    #[test]
    fn test_macro_dispatch_result_and_result_returns() {
        let mut runtime = Runtime::new();
        let (env, log) = MacroFlowEnv::new();
        runtime.env_enter(Box::new(env));

        runtime
            .execute_str("#emit \"a\"\n#ok_with_result\n#stop_here\n#emit \"unreachable\"\n")
            .unwrap();
        assert_eq!(*log.lock().unwrap(), vec!["a", "ok"]);

        let err = runtime.execute_str("#fail_with_result\n").unwrap_err();
        assert!(err.to_string().contains("boom"));
    }
```

- [ ] **Step 2: Run test to verify it fails before macro update**

Run: `cargo test --manifest-path koilang-rs/Cargo.toml test_macro_dispatch_result_and_result_returns`
Expected: FAIL (currently `#[command_handler]` ignores return values and always returns `DispatchResult::Continue`, so `#stop_here` does not return and `#fail_with_result` does not propagate error).

- [ ] **Step 3: Update `koilang-rs/koilang-macros/src/lib.rs` to inspect `method.sig.output`**

Add helper in `koilang-rs/koilang-macros/src/lib.rs`:

```rust
enum HandlerReturnKind {
    Unit,
    DispatchResult,
    Result,
}

fn classify_return_type(output: &syn::ReturnType) -> syn::Result<HandlerReturnKind> {
    match output {
        syn::ReturnType::Default => Ok(HandlerReturnKind::Unit),
        syn::ReturnType::Type(_, ty) => match &**ty {
            Type::Tuple(tuple) if tuple.elems.is_empty() => Ok(HandlerReturnKind::Unit),
            Type::Path(type_path) => {
                let last = type_path
                    .path
                    .segments
                    .last()
                    .map(|s| s.ident.to_string())
                    .unwrap_or_default();
                match last.as_str() {
                    "DispatchResult" => Ok(HandlerReturnKind::DispatchResult),
                    "Result" => Ok(HandlerReturnKind::Result),
                    other => Err(syn::Error::new_spanned(
                        ty,
                        format!(
                            "unsupported #[command] return type '{}'; expected (), DispatchResult, or Result<()>",
                            other
                        ),
                    )),
                }
            }
            _ => Err(syn::Error::new_spanned(
                ty,
                "unsupported #[command] return type; expected (), DispatchResult, or Result<()>",
            )),
        },
    }
}
```

And in `command_handler` match-arm generation:

```rust
        let return_kind = match classify_return_type(&method.sig.output) {
            Ok(kind) => kind,
            Err(e) => return e.to_compile_error().into(),
        };

        let call_expr = match return_kind {
            HandlerReturnKind::Unit => quote! {
                self.#method_ident(#(#arg_expressions),*);
                #koi::DispatchResult::Continue
            },
            HandlerReturnKind::DispatchResult => quote! {
                self.#method_ident(#(#arg_expressions),*)
            },
            HandlerReturnKind::Result => quote! {
                match self.#method_ident(#(#arg_expressions),*) {
                    Ok(()) => #koi::DispatchResult::Continue,
                    Err(e) => #koi::DispatchResult::Error(e.into()),
                }
            },
        };

        let match_arm = quote! {
            #cmd_name_lit => {
                #(#arg_extractions)*
                #call_expr
            }
        };
```

- [ ] **Step 4: Run tests to verify PASS**

Run: `cargo test --manifest-path koilang-rs/Cargo.toml`
Expected: PASS (including `test_macro_dispatch_result_and_result_returns`).

- [ ] **Step 5: Commit Task 3**

```bash
git -C koilang-rs add koilang-macros/src/lib.rs src/lib.rs
git -C koilang-rs commit -m "feat(macros): support DispatchResult and Result<()> returns in #[command_handler]"
```

---

### Task 4: Comprehensive Multi-File Integration Test Suite (`tests/multi_file.rs`)

**Files:**
- Create: `koilang-rs/tests/multi_file.rs`

**Interfaces:**
- Consumes: Public API of `koilang` (`Runtime`, `CommandHandler`, `#[command_handler]`, `#[command]`, `DispatchResult`, `KoiError`, `SourceId`, `SourceTarget`, `EntryPoint`, `SourceResolver`, `StringInputSource`, `Command`, `Value`)

- [ ] **Step 1: Write `koilang-rs/tests/multi_file.rs` covering all spec Section 8 scenarios**

Include tests for:
1. `test_streaming_nested_include_and_relative_paths`: `dir/a.koi` -> `sub/b.koi` -> `c.koi` -> back to `b.koi` -> back to `a.koi` with `cache_enabled == false`.
2. `test_streaming_early_return`: `#return` skips remaining commands in child file and resumes caller.
3. `test_streaming_switch_does_not_grow_call_stack`: `jump(next, EntryPoint::Start)` switches > `max_call_depth` (e.g. 20 switches with `max_call_depth = 4`) without error.
4. `test_cached_include_reuses_unit_without_reopening`: counting mock `SourceResolver` verifies `open()` called once across 3 `#include`s; then `invalidate_source` triggers a second `open()`.
5. `test_cross_file_jump_to_label_with_lazy_probing`: `a.koi` jumps to `b.koi` at `EntryPoint::Label("target")` before `b.koi` has ever been parsed, using `set_label_extractor`.
6. `test_ping_pong_cross_file_jumps`: `a.koi` <-> `b.koi` jumping between labels multiple times reusing cached commands.
7. `test_same_file_subroutine_call_and_recursion`: `call_at(SourceTarget::Current, EntryPoint::Label("sub"))` + `ret()` with bounded recursion (`n = 3 -> 2 -> 1 -> 0`) proving multiple frames safely share one `ScriptUnit`.
8. `test_custom_in_memory_resolver_and_direct_source`: custom `HashMap<String, String>` resolver + `call(SourceTarget::direct(StringInputSource::new(...)))` mid-execution.
9. `test_cycle_include_hits_max_call_depth_with_stack_trace`: `a -> b -> a` returns `KoiError::MaxCallDepthExceeded` with full `stack`.
10. `test_atomic_rollback_on_missing_file_and_label`: missing file / missing label / out-of-bounds position preserves `call_stack` trace and fails cleanly.
11. `test_streaming_mode_rejects_position_and_label_entries`: returns `KoiError::CacheRequired`.
12. `test_lifecycle_hooks_and_env_stack_orthogonality`: `@start` and `@end` each fire exactly once across multi-file `#include` + `jump`; `env_enter` inside included file remains active after returning to caller.
13. `test_dynamic_cache_switching_across_files`: `#enable_cache` and `#disable_cache` mid-execution across files work cleanly.
14. `test_probe_until_does_not_jump`: verifies `runtime.probe_until(...)` fills cache without jumping over intermediate commands.

- [ ] **Step 2: Run full test suite**

Run: `cargo test --manifest-path koilang-rs/Cargo.toml`
Expected: PASS (all unit tests, doc tests, and integration tests pass with 0 warnings/errors).

- [ ] **Step 3: Commit Task 4**

```bash
git -C koilang-rs add tests/multi_file.rs
git -C koilang-rs commit -m "test(runtime): add comprehensive multi-file execution and jump integration tests"
```
