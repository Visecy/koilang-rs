//! Error and control-flow types for KoiLang runtime operations.

use crate::source::{CallFrameInfo, EntryPoint, SourceTarget};
use koicore::command::Command;
use std::fmt;
use std::io;
use thiserror::Error;

/// Predicate type used by [`DispatchResult::Probe`].
pub type ProbeStrategy = Box<dyn FnMut(&Command, usize) -> bool>;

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

    /// Parse error from koicore (boxed to keep `KoiError` small).
    #[error("Parse error: {0}")]
    Parse(#[from] Box<koicore::parser::ParseError>),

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

    /// Maximum call depth exceeded (e.g. circular `#include`).
    #[error("Max call depth ({limit}) exceeded: {}", format_stack(.stack))]
    MaxCallDepthExceeded {
        /// Configured call stack depth limit.
        limit: usize,
        /// Call stack snapshot at the point of overflow.
        stack: Vec<CallFrameInfo>,
    },

    /// Target label not found in unit.
    #[error("Label '{label}' not found in '{source_name}'")]
    LabelNotFound {
        /// Source display name.
        source_name: String,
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

impl From<koicore::parser::ParseError> for KoiError {
    fn from(err: koicore::parser::ParseError) -> Self {
        Self::Parse(Box::new(err))
    }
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
        strategy: ProbeStrategy,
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
                write!(
                    f,
                    "DispatchResult::Probe {{ offset: {}, jump: {} }}",
                    offset, jump
                )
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
