//! Error and control-flow types for KoiLang runtime operations.

use crate::source::{CallFrameInfo, EntryPoint, SourceTarget};
use koicore::{AstCommand, Command, Diagnostic, DiagnosticLabel};
use std::any::Any;
use std::fmt;
use std::io;
use thiserror::Error;

/// Predicate type used by [`DispatchResult::Probe`].
pub type ProbeStrategy = Box<dyn FnMut(&Command, usize) -> bool + Send>;

/// Type-erased, `Send` payload passed out when a handler yields control back to the caller,
/// or passed back into the runtime via `resume_with`.
pub struct YieldValue(Box<dyn Any + Send>);

impl YieldValue {
    /// Wrap any `Send + 'static` value as a [`YieldValue`].
    pub fn new<T: Send + 'static>(value: T) -> Self {
        Self(Box::new(value))
    }

    /// Create an empty (`()`) yield payload.
    pub fn empty() -> Self {
        Self(Box::new(()))
    }

    /// Return `true` if this yield payload holds the unit `()` value.
    pub fn is_empty(&self) -> bool {
        self.0.is::<()>()
    }

    /// Attempt to downcast by value into `T`.
    pub fn downcast<T: 'static>(self) -> std::result::Result<T, Self> {
        self.0.downcast::<T>().map(|b| *b).map_err(Self)
    }

    /// Attempt to borrow the underlying value as `&T`.
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }
}

impl Default for YieldValue {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for YieldValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            write!(f, "YieldValue(())")
        } else {
            write!(f, "YieldValue(..)")
        }
    }
}

/// Outcome of advancing a [`Runtime`](crate::Runtime) by one step or running until yield.
#[derive(Debug)]
pub enum StepOutcome {
    /// Executed one command (including any control-flow transition); more commands may remain.
    Stepped,
    /// Execution suspended because a handler returned [`DispatchResult::Yield`].
    Yielded(YieldValue),
    /// Execution reached the end of the call stack and closed its lifecycle session.
    Finished,
}

impl StepOutcome {
    /// Return `true` if the outcome is [`StepOutcome::Stepped`].
    pub fn is_stepped(&self) -> bool {
        matches!(self, Self::Stepped)
    }

    /// Return `true` if the outcome is [`StepOutcome::Yielded`].
    pub fn is_yielded(&self) -> bool {
        matches!(self, Self::Yielded(_))
    }

    /// Return `true` if the outcome is [`StepOutcome::Finished`].
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Finished)
    }

    /// Consume the outcome and return the yielded payload if [`StepOutcome::Yielded`].
    pub fn into_yielded(self) -> Option<YieldValue> {
        match self {
            Self::Yielded(v) => Some(v),
            _ => None,
        }
    }
}

/// Identifies which part of a command caused an argument error for span highlighting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgTarget {
    /// Highlight the `n`-th positional argument (falls back to command span if missing).
    Positional(usize),
    /// Highlight the named keyword parameter `key(...)` (falls back to command span if missing).
    Keyword(String),
    /// Highlight the command as a whole.
    Command,
}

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

    /// Argument binding or type mismatch error targeting a specific parameter span.
    #[error("{message}")]
    Argument {
        /// Which argument token should be highlighted in diagnostics.
        target: ArgTarget,
        /// Human-readable error message.
        message: String,
    },

    /// Command not found error.
    #[error("Command '{name}' not found")]
    CommandNotFound {
        /// Command name that was not found.
        name: String,
    },

    /// Parse error from koicore (boxed to keep `KoiError` small).
    #[error("{0}")]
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

    /// Error enriched with the active script call stack and optional rendered [`Diagnostic`].
    #[error("{}", format_with_trace(.source, .stack, .diagnostic.as_deref()))]
    WithTrace {
        /// Underlying error.
        #[source]
        source: Box<KoiError>,
        /// Script call stack snapshot.
        stack: Vec<CallFrameInfo>,
        /// Pre-built span-accurate diagnostic, if source AST was available.
        diagnostic: Option<Box<Diagnostic>>,
    },
}

fn format_with_trace(
    source: &KoiError,
    stack: &[CallFrameInfo],
    diagnostic: Option<&Diagnostic>,
) -> String {
    if let Some(diag) = diagnostic {
        diag.to_string()
    } else if stack.is_empty() {
        source.to_string()
    } else {
        format!("{} (stack: {})", source, format_stack(stack))
    }
}

impl From<koicore::parser::ParseError> for KoiError {
    fn from(err: koicore::parser::ParseError) -> Self {
        Self::Parse(Box::new(err))
    }
}

/// Result of command dispatch.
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
    /// Suspend execution and hand control (plus an optional payload) back to the caller.
    Yield(YieldValue),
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
            Self::Yield(v) => write!(f, "DispatchResult::Yield({:?})", v),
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

    /// Create an argument error targeting a specific parameter span.
    pub fn argument(target: ArgTarget, message: impl Into<String>) -> Self {
        Self::Argument {
            target,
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

    /// Attach a non-empty script call stack trace (without AST snippet).
    pub fn with_trace(self, stack: Vec<CallFrameInfo>) -> Self {
        self.with_context(stack, None)
    }

    /// Attach script call stack and build a span-accurate [`Diagnostic`] from `ast` when present.
    pub fn with_context(self, stack: Vec<CallFrameInfo>, ast: Option<&AstCommand>) -> Self {
        if stack.is_empty() && ast.is_none() {
            return self;
        }
        match self {
            Self::WithTrace { .. } | Self::MaxCallDepthExceeded { .. } => self,
            other => {
                let diagnostic = other.build_diagnostic(&stack, ast).map(Box::new);
                Self::WithTrace {
                    source: Box::new(other),
                    stack,
                    diagnostic,
                }
            }
        }
    }

    fn build_diagnostic(
        &self,
        stack: &[CallFrameInfo],
        ast: Option<&AstCommand>,
    ) -> Option<Diagnostic> {
        if let Self::Parse(parse_err) = self {
            let mut diag = parse_err.to_diagnostic();
            if !stack.is_empty() {
                diag = diag.with_note(format!("stack: {}", format_stack(stack)));
            }
            return Some(diag);
        }

        let ast = ast?;
        let (title, message, target_span) = match self {
            Self::CommandNotFound { name } => (
                "CommandNotFound",
                format!("command '{}' not found", name),
                ast.name_span(),
            ),
            Self::Argument { target, message } => {
                let span = match target {
                    ArgTarget::Positional(idx) => ast.arg_span(*idx).unwrap_or(ast.span),
                    ArgTarget::Keyword(key) => ast
                        .kwarg_value_span(key)
                        .or_else(|| ast.kwarg_span(key))
                        .unwrap_or(ast.span),
                    ArgTarget::Command => ast.span,
                };
                ("ArgumentError", message.clone(), span)
            }
            _ => ("RuntimeError", self.to_string(), ast.span),
        };

        let mut loc = ast.location_of(target_span);
        if let Some(top) = stack.last()
            && loc.filename == "<string>"
        {
            loc.filename = top.display_name.clone();
        }

        let mut diag = Diagnostic::new(title, message.clone())
            .with_location(loc)
            .with_snippet(
                ast.raw_text.clone(),
                ast.snippet_base_offset,
                ast.location.start.line,
            )
            .with_label(DiagnosticLabel::primary(target_span, Some(message)));

        if !stack.is_empty() {
            diag = diag.with_note(format!("stack: {}", format_stack(stack)));
        }
        Some(diag)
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

    /// Return the rendered [`Diagnostic`] attached to this error, if available.
    pub fn diagnostic(&self) -> Option<&Diagnostic> {
        match self {
            Self::WithTrace { diagnostic, .. } => diagnostic.as_deref(),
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
            location: None,
        };
        let err = KoiError::command_not_found("foo")
            .with_trace(vec![frame.clone()])
            .with_trace(vec![frame]);
        assert!(matches!(err.root_cause(), KoiError::CommandNotFound { name } if name == "foo"));
        assert_eq!(err.call_stack().unwrap().len(), 1);
        assert!(err.to_string().contains("a.koi@2"));
    }
}
