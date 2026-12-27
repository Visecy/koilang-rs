//! Runtime module for KoiLang execution.
//!
//! This module provides the [`Runtime`] struct which orchestrates KoiLang script execution,
//! including safe environment stack management, middleware interception, per-source unit caching,
//! and unified single-file / multi-file control flow (`call`, `jump`, `ret`, `probe`).

use crate::error::{DispatchResult, KoiError, Result, StepOutcome, YieldValue};
use crate::handler::{AsyncCommandHandler, BoxFuture, CommandHandler};
use crate::source::{
    CallFrame, CallFrameInfo, EntryPoint, ExecutionSnapshot, FileSourceResolver, FrameSnapshot,
    ScriptUnit, SourceId, SourceResolver, SourceTarget,
};
use crate::writer::Writer;
use koicore::AstCommand;
use koicore::command::{Command, CompositeValue, Parameter, Value};
use koicore::parser::{Parser, ParserConfig, StringInputSource, TextInputSource};
use koicore::writer::WriterConfig;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
enum MiddlewareEntry {
    Sync(Arc<MiddlewareFn>),
    Async(Arc<AsyncMiddlewareFn>),
}

/// Continuation handle passed to synchronous middleware functions to invoke the remainder of the chain.
pub struct Next<'a> {
    middlewares: &'a [MiddlewareEntry],
    index: usize,
}

impl<'a> Next<'a> {
    /// Invoke the next middleware in the chain, or dispatch the command to the environment stack.
    pub fn run(self, runtime: &mut Runtime, cmd: &Command) -> DispatchResult {
        match self.middlewares.get(self.index) {
            Some(MiddlewareEntry::Sync(mw)) => {
                let next = Next {
                    middlewares: self.middlewares,
                    index: self.index + 1,
                };
                mw(runtime, cmd, next)
            }
            Some(MiddlewareEntry::Async(_)) => DispatchResult::Error(KoiError::runtime(
                "Async middleware cannot run in synchronous mode; use execute_async() / step_async()",
            )),
            None => runtime.execute_command_internal(cmd),
        }
    }
}

/// Continuation handle passed to asynchronous middleware functions to invoke the remainder of the chain.
pub struct AsyncNext<'a> {
    middlewares: &'a [MiddlewareEntry],
    index: usize,
}

impl<'a> AsyncNext<'a> {
    /// Invoke the next middleware in the chain, or dispatch the command asynchronously
    /// to the environment stack (supporting both sync and async handlers).
    pub fn run<'b>(
        self,
        runtime: &'b mut Runtime,
        cmd: &'b Command,
    ) -> BoxFuture<'b, DispatchResult>
    where
        'a: 'b,
    {
        Box::pin(async move {
            match self.middlewares.get(self.index) {
                Some(MiddlewareEntry::Async(mw)) => {
                    let next = AsyncNext {
                        middlewares: self.middlewares,
                        index: self.index + 1,
                    };
                    mw(runtime, cmd, next).await
                }
                Some(MiddlewareEntry::Sync(mw)) => {
                    let next = Next {
                        middlewares: self.middlewares,
                        index: self.index + 1,
                    };
                    mw(runtime, cmd, next)
                }
                None => runtime.execute_command_internal_async(cmd).await,
            }
        })
    }
}

/// Type alias for synchronous middleware functions intercepting command dispatch.
pub type MiddlewareFn =
    dyn Fn(&mut Runtime, &Command, Next<'_>) -> DispatchResult + Send + Sync + 'static;

/// Type alias for asynchronous middleware functions intercepting command dispatch.
pub type AsyncMiddlewareFn = dyn for<'a> Fn(&'a mut Runtime, &'a Command, AsyncNext<'a>) -> BoxFuture<'a, DispatchResult>
    + Send
    + Sync
    + 'static;

/// Type alias for a runtime-level label extractor callback.
pub type LabelExtractorFn = dyn Fn(&Command) -> Option<String> + Send + 'static;

/// Default maximum call stack depth (guards against circular `#include`).
pub const DEFAULT_MAX_CALL_DEPTH: usize = 64;

enum EnvHandler {
    Sync(Box<dyn CommandHandler>),
    Async(Box<dyn AsyncCommandHandler>),
}

struct EnvSlot {
    id: u64,
    handler: Option<EnvHandler>,
    pending_start: bool,
}

enum FetchStep {
    Command { ast: AstCommand, exec_pos: usize },
    Finished,
}

/// Runtime for executing KoiLang scripts across one or multiple files/sources.
pub struct Runtime {
    /// Stack of environments for command handling (orthogonal to `call_stack`).
    env_stack: Vec<EnvSlot>,

    /// Monotonic identifier for environment slots.
    next_env_id: u64,

    /// Middleware chain (executed in registration order).
    middleware: Vec<MiddlewareEntry>,

    /// Parser configuration.
    parser_config: Option<ParserConfig>,

    /// Currently executing command (for context).
    current_command: Option<Command>,

    /// Currently executing spanned AST command, when running from a parser source.
    current_ast: Option<AstCommand>,

    /// Pluggable source resolver for logical paths/module identifiers.
    resolver: Box<dyn SourceResolver>,

    /// Optional extractor used when lazily probing units for labels.
    label_extractor: Option<Box<LabelExtractorFn>>,

    /// Whether command caching is enabled.
    cache_enabled: bool,

    /// Maximum allowed call stack depth (0 means unlimited).
    max_call_depth: usize,

    /// Monotonic counter for anonymous/transient unit IDs.
    next_anon_id: u64,

    /// Per-source script units (active units plus persistent cached units).
    units: HashMap<SourceId, ScriptUnit>,

    /// Explicit execution frame stack driven by the trampoline / stepper.
    call_stack: Vec<CallFrame>,

    /// Session depth for lifecycle management (`@start` / `@end`).
    lifecycle_depth: usize,

    /// Whether an active execution started via `start*` / `restore*` owns a lifecycle frame.
    session_active: bool,

    /// Whether execution is currently suspended at a `Yield` point.
    suspended: bool,

    /// Optional value sent back into the runtime via `resume_with`.
    resume_value: Option<YieldValue>,
}

impl Runtime {
    /// Create a new runtime with default settings (`FileSourceResolver`, cache disabled).
    pub fn new() -> Self {
        Self {
            env_stack: Vec::new(),
            next_env_id: 1,
            middleware: Vec::new(),
            parser_config: None,
            current_command: None,
            current_ast: None,
            resolver: Box::new(FileSourceResolver),
            label_extractor: None,
            cache_enabled: false,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            next_anon_id: 1,
            units: HashMap::new(),
            call_stack: Vec::new(),
            lifecycle_depth: 0,
            session_active: false,
            suspended: false,
            resume_value: None,
        }
    }

    /// Create a new runtime with parser configuration.
    pub fn with_config(config: ParserConfig) -> Self {
        let mut runtime = Self::new();
        runtime.parser_config = Some(config);
        runtime
    }

    /// Create a [`Writer`] inheriting `command_threshold` from this runtime's parser config
    /// when `config` is `None`.
    pub fn get_writer<W: Write>(
        &self,
        writer: W,
        config: Option<WriterConfig>,
    ) -> Result<Writer<W>> {
        let effective_config = match config {
            Some(c) => c,
            None => {
                let mut c = WriterConfig::default();
                if let Some(ref pc) = self.parser_config {
                    c.command_threshold = pc.command_threshold;
                }
                c
            }
        };
        Writer::new(writer, Some(effective_config))
    }

    /// Replace the source resolver (defaults to [`FileSourceResolver`]).
    pub fn set_resolver(&mut self, resolver: Box<dyn SourceResolver>) {
        self.resolver = resolver;
    }

    /// Configure a label extractor callback used for lazy cross-file and forward label probing.
    pub fn set_label_extractor<F>(&mut self, extractor: F)
    where
        F: Fn(&Command) -> Option<String> + Send + 'static,
    {
        self.label_extractor = Some(Box::new(extractor));
    }

    /// Set the maximum allowed call stack depth (`0` disables the limit).
    pub fn set_max_call_depth(&mut self, depth: usize) {
        self.max_call_depth = depth;
    }

    /// Get the configured maximum call stack depth.
    pub fn max_call_depth(&self) -> usize {
        self.max_call_depth
    }

    /// Check if cache is enabled.
    pub fn is_cache_enabled(&self) -> bool {
        self.cache_enabled
    }

    /// Enable command caching.
    pub fn enable_cache(&mut self) {
        self.cache_enabled = true;
    }

    /// Disable command caching, clear cached commands/labels, and drop inactive cached units.
    ///
    /// Active frames' live parsers are preserved so streaming execution continues uninterrupted.
    pub fn disable_cache(&mut self) {
        self.cache_enabled = false;
        let active_ids: HashSet<SourceId> =
            self.call_stack.iter().map(|f| f.unit_id.clone()).collect();
        self.units.retain(|id, _| active_ids.contains(id));
        for unit in self.units.values_mut() {
            unit.commands.clear();
            unit.labels.clear();
            unit.labels_scanned_up_to = 0;
            unit.persistent = false;
        }
    }

    /// Invalidate a cached source so the next load re-opens it via the resolver.
    ///
    /// If the source is currently on the active call stack, it is detached into a
    /// transient anonymous unit so the active frame finishes cleanly while freeing
    /// the named cache slot immediately.
    pub fn invalidate_source(&mut self, id: &SourceId) {
        let is_active = self.call_stack.iter().any(|f| &f.unit_id == id);
        if !is_active {
            self.units.remove(id);
            return;
        }
        if let Some(mut unit) = self.units.remove(id) {
            let anon_id = self.alloc_anonymous_id();
            unit.id = anon_id.clone();
            unit.persistent = false;
            for frame in &mut self.call_stack {
                if &frame.unit_id == id {
                    frame.unit_id = anon_id.clone();
                }
            }
            self.units.insert(anon_id, unit);
        }
    }

    /// Return the logical source identifier of the top call frame, if executing.
    pub fn current_source(&self) -> Option<&SourceId> {
        let frame = self.call_stack.last()?;
        let unit = self.units.get(&frame.unit_id)?;
        Some(unit.resolved_id.as_ref().unwrap_or(&unit.id))
    }

    /// Get the current command index in the top call frame, if executing.
    pub fn current_position(&self) -> Option<usize> {
        self.call_stack.last().and_then(|f| f.current_pos)
    }

    /// Return a read-only snapshot of the current script call stack.
    pub fn call_stack(&self) -> Vec<CallFrameInfo> {
        self.call_stack
            .iter()
            .filter_map(|frame| {
                let unit = self.units.get(&frame.unit_id)?;
                Some(CallFrameInfo {
                    source_id: unit.resolved_id.clone().unwrap_or_else(|| unit.id.clone()),
                    display_name: unit.display_name.clone(),
                    position: frame.current_pos,
                    location: frame.current_location.clone(),
                })
            })
            .collect()
    }

    /// Register a label in the current frame's script unit.
    pub fn register_label(&mut self, label: &str, position: Option<usize>) -> Result<()> {
        if !self.cache_enabled {
            return Err(KoiError::cache_required("registering labels"));
        }

        let (unit_id, pos) = {
            let frame = self
                .call_stack
                .last()
                .ok_or_else(|| KoiError::runtime("No active call frame to register label"))?;
            let pos = position
                .or(frame.current_pos)
                .ok_or_else(|| KoiError::runtime("No current position available for label"))?;
            (frame.unit_id.clone(), pos)
        };

        let unit = self
            .units
            .get_mut(&unit_id)
            .ok_or_else(|| KoiError::runtime("Active script unit missing"))?;

        if pos >= unit.commands.len() {
            return Err(KoiError::PositionOutOfBounds {
                position: pos,
                len: unit.commands.len(),
            });
        }

        if let Some(&existing) = unit.labels.get(label) {
            if existing == pos {
                return Ok(());
            }
            return Err(KoiError::runtime(format!(
                "Label '{}' already registered at position {}",
                label, existing
            )));
        }

        unit.labels.insert(label.to_string(), pos);
        Ok(())
    }

    /// Push a new frame for `target` starting from [`EntryPoint::Start`] (e.g. `#include`).
    pub fn call(&self, target: impl Into<SourceTarget>) -> DispatchResult {
        self.call_at(target, EntryPoint::Start)
    }

    /// Push a new frame for `target` starting at `entry` (e.g. `#call "lib.koi" "fn"`).
    pub fn call_at(&self, target: impl Into<SourceTarget>, entry: EntryPoint) -> DispatchResult {
        DispatchResult::Call {
            target: target.into(),
            entry,
        }
    }

    /// Move or switch the current frame to `target` at `entry` without pushing a return frame.
    pub fn jump(&self, target: impl Into<SourceTarget>, entry: EntryPoint) -> DispatchResult {
        DispatchResult::Jump {
            target: target.into(),
            entry,
        }
    }

    /// Jump to a specific command index in the current unit.
    pub fn jump_to_position(&self, position: usize) -> DispatchResult {
        self.jump(SourceTarget::Current, EntryPoint::Position(position))
    }

    /// Jump to a named label in the current unit.
    pub fn jump_to_label(&self, label: &str) -> DispatchResult {
        self.jump(SourceTarget::Current, EntryPoint::Label(label.to_string()))
    }

    /// Return early from the current call frame (e.g. `#return`).
    pub fn ret(&self) -> DispatchResult {
        DispatchResult::Return
    }

    /// Suspend execution with an empty `()` payload, handing control back to the caller.
    pub fn yield_now(&self) -> DispatchResult {
        DispatchResult::Yield(YieldValue::empty())
    }

    /// Suspend execution with a typed `Send + 'static` payload, handing control back to the caller.
    pub fn yield_value<T: Send + 'static>(&self, value: T) -> DispatchResult {
        DispatchResult::Yield(YieldValue::new(value))
    }

    /// Store a resume value to be consumed by a subsequent handler via [`Runtime::take_resume_value`].
    pub fn set_resume_value<T: Send + 'static>(&mut self, value: T) {
        self.resume_value = Some(YieldValue::new(value));
    }

    /// Take the value passed via [`Runtime::resume_with`] or [`Runtime::set_resume_value`], if any.
    pub fn take_resume_value(&mut self) -> Option<YieldValue> {
        self.resume_value.take()
    }

    /// Return `true` if a script execution session is currently active (running or suspended).
    pub fn is_running(&self) -> bool {
        self.session_active || !self.call_stack.is_empty()
    }

    /// Return `true` if execution is currently suspended at a `Yield` point.
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// Scan forward in the current unit and jump to the first command matching `strategy`.
    pub fn scan_and_jump<F>(&self, strategy: F, offset: i32) -> DispatchResult
    where
        F: FnMut(&Command, usize) -> bool + Send + 'static,
    {
        if !self.cache_enabled {
            return DispatchResult::Error(KoiError::cache_required("scan_and_jump"));
        }

        DispatchResult::Probe {
            strategy: Box::new(strategy),
            offset,
            jump: true,
        }
    }

    /// Probe forward in the current unit to fill cache until `strategy` matches, without jumping.
    pub fn probe_until<F>(&self, strategy: F) -> DispatchResult
    where
        F: FnMut(&Command, usize) -> bool + Send + 'static,
    {
        if !self.cache_enabled {
            return DispatchResult::Error(KoiError::cache_required("probe_until"));
        }

        DispatchResult::Probe {
            strategy: Box::new(strategy),
            offset: 0,
            jump: false,
        }
    }

    /// Jump to a matching end marker in the current unit, respecting nesting depth.
    pub fn jump_to_matching(
        &self,
        start: &str,
        end: &str,
        alternative: Option<&str>,
        offset: i32,
    ) -> DispatchResult {
        let start = start.to_string();
        let end = end.to_string();
        let alternative = alternative.map(|s| s.to_string());
        let mut depth = 1i32;

        self.scan_and_jump(
            move |cmd, _| {
                let name = cmd.name();
                if name == start {
                    depth += 1;
                } else if name == end {
                    depth -= 1;
                    if depth == 0 {
                        return true;
                    }
                } else if depth == 1
                    && let Some(ref alt) = alternative
                    && name == alt
                {
                    return true;
                }
                false
            },
            offset,
        )
    }

    fn begin_lifecycle(&mut self) {
        let is_outermost = self.lifecycle_depth == 0;
        self.lifecycle_depth += 1;

        if is_outermost {
            let ids: Vec<u64> = self.env_stack.iter().map(|s| s.id).collect();
            for id in ids {
                let _ = self.invoke_slot_by_id(id, "@start", &[], &HashMap::new());
            }
        }
    }

    fn end_lifecycle(&mut self) {
        if self.lifecycle_depth == 0 {
            return;
        }
        self.lifecycle_depth -= 1;

        if self.lifecycle_depth == 0 {
            let ids: Vec<u64> = self.env_stack.iter().rev().map(|s| s.id).collect();
            for id in ids {
                let _ = self.invoke_slot_by_id(id, "@end", &[], &HashMap::new());
            }
        }
    }

    async fn begin_lifecycle_async(&mut self) {
        let is_outermost = self.lifecycle_depth == 0;
        self.lifecycle_depth += 1;

        if is_outermost {
            let ids: Vec<u64> = self.env_stack.iter().map(|s| s.id).collect();
            for id in ids {
                if let Some(slot) = self.env_stack.iter_mut().find(|s| s.id == id) {
                    slot.pending_start = false;
                }
                let _ = self
                    .invoke_slot_by_id_async(id, "@start", &[], &HashMap::new())
                    .await;
            }
        }
    }

    async fn end_lifecycle_async(&mut self) {
        if self.lifecycle_depth == 0 {
            return;
        }
        self.lifecycle_depth -= 1;

        if self.lifecycle_depth == 0 {
            let ids: Vec<u64> = self.env_stack.iter().rev().map(|s| s.id).collect();
            for id in ids {
                let _ = self
                    .invoke_slot_by_id_async(id, "@end", &[], &HashMap::new())
                    .await;
            }
        }
    }

    async fn flush_pending_starts_async(&mut self) {
        if self.lifecycle_depth == 0 {
            return;
        }
        let pending_ids: Vec<u64> = self
            .env_stack
            .iter_mut()
            .filter_map(|s| {
                if s.pending_start {
                    s.pending_start = false;
                    Some(s.id)
                } else {
                    None
                }
            })
            .collect();
        for id in pending_ids {
            let _ = self
                .invoke_slot_by_id_async(id, "@start", &[], &HashMap::new())
                .await;
        }
    }

    /// Group multiple synchronous executions under a single `@start` / `@end` lifecycle session.
    pub fn run_session<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.begin_lifecycle();
        let result = f(self);
        self.end_lifecycle();
        result
    }

    /// Group multiple asynchronous executions under a single `@start` / `@end` lifecycle session.
    pub async fn run_session_async<F, R>(&mut self, f: F) -> R
    where
        F: for<'a> FnOnce(&'a mut Self) -> BoxFuture<'a, R>,
    {
        self.begin_lifecycle_async().await;
        let result = f(self).await;
        self.end_lifecycle_async().await;
        result
    }

    /// Enter a synchronous environment (push to stack).
    ///
    /// Dispatches `@start` to the new environment if inside an active session.
    pub fn env_enter(&mut self, env: Box<dyn CommandHandler>) {
        let id = self.next_env_id;
        self.next_env_id += 1;
        self.env_stack.push(EnvSlot {
            id,
            handler: Some(EnvHandler::Sync(env)),
            pending_start: false,
        });

        if self.lifecycle_depth > 0 {
            let _ = self.invoke_slot_by_id(id, "@start", &[], &HashMap::new());
        }
    }

    /// Enter an asynchronous environment (push to stack).
    ///
    /// When called before starting a session, `@start` is awaited when the session begins.
    /// When called inside an already active session, `@start` is queued and awaited automatically
    /// before the next async command dispatch (or call [`Runtime::env_enter_live_async`] to await
    /// `@start` immediately).
    pub fn env_enter_async(&mut self, env: Box<dyn AsyncCommandHandler>) {
        let id = self.next_env_id;
        self.next_env_id += 1;
        self.env_stack.push(EnvSlot {
            id,
            handler: Some(EnvHandler::Async(env)),
            pending_start: self.lifecycle_depth > 0,
        });
    }

    /// Enter an asynchronous environment and immediately await its `@start` hook if inside a session.
    pub async fn env_enter_live_async(&mut self, env: Box<dyn AsyncCommandHandler>) {
        let id = self.next_env_id;
        self.next_env_id += 1;
        self.env_stack.push(EnvSlot {
            id,
            handler: Some(EnvHandler::Async(env)),
            pending_start: false,
        });

        if self.lifecycle_depth > 0 {
            let _ = self
                .invoke_slot_by_id_async(id, "@start", &[], &HashMap::new())
                .await;
        }
    }

    /// Exit the top environment (pop from stack) synchronously.
    ///
    /// Dispatches `@end` if inside an active session and the environment is synchronous.
    /// For asynchronous environments inside an active session, prefer [`Runtime::env_exit_async`].
    pub fn env_exit(&mut self) {
        if let Some(slot) = self.env_stack.pop()
            && let Some(EnvHandler::Sync(mut env)) = slot.handler
            && self.lifecycle_depth > 0
        {
            let _ = env.handle_command("@end", &[], &HashMap::new(), self);
        }
    }

    /// Exit the top environment (pop from stack) asynchronously, awaiting `@end` if inside a session.
    pub async fn env_exit_async(&mut self) {
        if let Some(slot) = self.env_stack.pop()
            && let Some(handler) = slot.handler
            && self.lifecycle_depth > 0
        {
            match handler {
                EnvHandler::Sync(mut env) => {
                    let _ = env.handle_command("@end", &[], &HashMap::new(), self);
                }
                EnvHandler::Async(mut env) => {
                    let _ = env
                        .handle_command_async("@end", &[], &HashMap::new(), self)
                        .await;
                }
            }
        }
    }

    /// Add synchronous middleware to the chain.
    ///
    /// Middlewares run in registration order around every dispatched command.
    pub fn add_middleware<F>(&mut self, middleware: F)
    where
        F: Fn(&mut Runtime, &Command, Next<'_>) -> DispatchResult + Send + Sync + 'static,
    {
        self.middleware
            .push(MiddlewareEntry::Sync(Arc::new(middleware)));
    }

    /// Add asynchronous middleware to the chain.
    ///
    /// Async middlewares run in registration order during `execute_async()` / `step_async()`
    /// and can wrap both synchronous and asynchronous command handlers.
    pub fn add_async_middleware<F>(&mut self, middleware: F)
    where
        F: for<'a> Fn(&'a mut Runtime, &'a Command, AsyncNext<'a>) -> BoxFuture<'a, DispatchResult>
            + Send
            + Sync
            + 'static,
    {
        self.middleware
            .push(MiddlewareEntry::Async(Arc::new(middleware)));
    }

    /// Safely take a handler out of its slot by `id`, invoke it synchronously with `&mut self`,
    /// and restore it afterward (or run `@end` if it was popped during execution).
    fn invoke_slot_by_id(
        &mut self,
        id: u64,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, CompositeValue>,
    ) -> Option<DispatchResult> {
        let idx = self.env_stack.iter().position(|s| s.id == id)?;
        match self.env_stack[idx].handler.as_ref()? {
            EnvHandler::Async(async_env) => {
                if name == "@start" || name == "@end" || !async_env.can_handle(name) {
                    return Some(DispatchResult::Error(KoiError::command_not_found(name)));
                }
                return Some(DispatchResult::Error(KoiError::runtime(format!(
                    "Async command '{}' cannot run in synchronous mode; use execute_async() / step_async()",
                    name
                ))));
            }
            EnvHandler::Sync(_) => {}
        }

        let Some(EnvHandler::Sync(mut env)) = self.env_stack[idx].handler.take() else {
            return None;
        };
        let res = env.handle_command(name, args, kwargs, self);

        if let Some(slot) = self.env_stack.iter_mut().find(|s| s.id == id) {
            slot.handler = Some(EnvHandler::Sync(env));
        } else if self.lifecycle_depth > 0 && name != "@end" {
            let _ = env.handle_command("@end", &[], &HashMap::new(), self);
        }

        Some(res)
    }

    /// Safely take a handler (sync or async) out of its slot by `id`, invoke it asynchronously,
    /// and restore it afterward (or await `@end` if it was popped during execution).
    fn invoke_slot_by_id_async<'a>(
        &'a mut self,
        id: u64,
        name: &'a str,
        args: &'a [Value],
        kwargs: &'a HashMap<String, CompositeValue>,
    ) -> BoxFuture<'a, Option<DispatchResult>> {
        Box::pin(async move {
            let idx = self.env_stack.iter().position(|s| s.id == id)?;
            let mut handler = self.env_stack[idx].handler.take()?;
            let res = match &mut handler {
                EnvHandler::Sync(env) => env.handle_command(name, args, kwargs, self),
                EnvHandler::Async(env) => env.handle_command_async(name, args, kwargs, self).await,
            };

            if let Some(slot) = self.env_stack.iter_mut().find(|s| s.id == id) {
                slot.handler = Some(handler);
            } else if self.lifecycle_depth > 0 && name != "@end" {
                match &mut handler {
                    EnvHandler::Sync(env) => {
                        let _ = env.handle_command("@end", &[], &HashMap::new(), self);
                    }
                    EnvHandler::Async(env) => {
                        let _ = env
                            .handle_command_async("@end", &[], &HashMap::new(), self)
                            .await;
                    }
                }
            }

            Some(res)
        })
    }

    fn alloc_anonymous_id(&mut self) -> SourceId {
        let id = self.next_anon_id;
        self.next_anon_id += 1;
        SourceId::Anonymous(id)
    }

    fn cleanup_unit_if_unused(&mut self, unit_id: &SourceId) {
        let still_referenced = self.call_stack.iter().any(|f| &f.unit_id == unit_id);
        if still_referenced {
            return;
        }
        let should_remove = self
            .units
            .get(unit_id)
            .map(|u| !u.persistent)
            .unwrap_or(false);
        if should_remove {
            self.units.remove(unit_id);
        }
    }

    fn fill_unit_cache_to(&mut self, unit_id: &SourceId, target_pos: usize) -> Result<()> {
        let unit = self
            .units
            .get_mut(unit_id)
            .ok_or_else(|| KoiError::runtime("Target script unit missing"))?;
        while unit.commands.len() <= target_pos {
            let Some(parser) = unit.parser.as_mut() else {
                unit.eof_reached = true;
                break;
            };
            match parser.next_ast() {
                Ok(Some(ast)) => unit.commands.push(ast),
                Ok(None) => {
                    unit.eof_reached = true;
                    unit.parser = None;
                    break;
                }
                Err(e) => return Err(KoiError::Parse(e)),
            }
        }
        Ok(())
    }

    fn probe_unit<F>(
        &mut self,
        unit_id: &SourceId,
        start_pos: usize,
        strategy: &mut F,
    ) -> Result<Option<usize>>
    where
        F: FnMut(&Command, usize) -> bool + ?Sized,
    {
        let unit = self
            .units
            .get_mut(unit_id)
            .ok_or_else(|| KoiError::runtime("Active script unit missing"))?;

        let mut pos = start_pos;
        loop {
            if pos < unit.commands.len() {
                let cmd = unit.commands[pos].to_command();
                if strategy(&cmd, pos) {
                    return Ok(Some(pos));
                }
                pos += 1;
                continue;
            }

            let Some(parser) = unit.parser.as_mut() else {
                unit.eof_reached = true;
                return Ok(None);
            };

            match parser.next_ast() {
                Ok(Some(ast)) => {
                    let cmd = ast.to_command();
                    unit.commands.push(ast);
                    if strategy(&cmd, pos) {
                        return Ok(Some(pos));
                    }
                    pos += 1;
                }
                Ok(None) => {
                    unit.eof_reached = true;
                    unit.parser = None;
                    return Ok(None);
                }
                Err(e) => return Err(KoiError::Parse(e)),
            }
        }
    }

    fn resolve_entry_on_unit(
        &mut self,
        unit_id: &SourceId,
        entry: &EntryPoint,
        allow_eof_pos: bool,
    ) -> Result<usize> {
        match entry {
            EntryPoint::Start => Ok(0),
            EntryPoint::Position(pos) => {
                if !self.cache_enabled {
                    return Err(KoiError::cache_required("jump to position"));
                }
                self.fill_unit_cache_to(unit_id, *pos)?;
                let (len, eof) = self
                    .units
                    .get(unit_id)
                    .map(|u| (u.commands.len(), u.eof_reached))
                    .unwrap_or((0, true));
                let valid = *pos < len || (allow_eof_pos && eof && *pos == len);
                if !valid {
                    return Err(KoiError::PositionOutOfBounds {
                        position: *pos,
                        len,
                    });
                }
                Ok(*pos)
            }
            EntryPoint::Label(label) => {
                if !self.cache_enabled {
                    return Err(KoiError::cache_required("jump to label"));
                }
                if let Some(&pos) = self.units.get(unit_id).and_then(|u| u.labels.get(label)) {
                    return Ok(pos);
                }

                if let Some(extractor) = self.label_extractor.as_ref() {
                    let unit = self
                        .units
                        .get_mut(unit_id)
                        .ok_or_else(|| KoiError::runtime("Target script unit missing"))?;

                    while unit.labels_scanned_up_to < unit.commands.len() {
                        let idx = unit.labels_scanned_up_to;
                        unit.labels_scanned_up_to += 1;
                        let cmd = unit.commands[idx].to_command();
                        if let Some(found) = extractor(&cmd) {
                            unit.labels.entry(found.clone()).or_insert(idx);
                            if found == *label {
                                return Ok(idx);
                            }
                        }
                    }

                    loop {
                        let Some(parser) = unit.parser.as_mut() else {
                            unit.eof_reached = true;
                            break;
                        };
                        match parser.next_ast() {
                            Ok(Some(ast)) => {
                                let idx = unit.commands.len();
                                let cmd = ast.to_command();
                                let found = extractor(&cmd);
                                unit.commands.push(ast);
                                unit.labels_scanned_up_to = idx + 1;
                                if let Some(found_name) = found {
                                    unit.labels.entry(found_name.clone()).or_insert(idx);
                                    if found_name == *label {
                                        return Ok(idx);
                                    }
                                }
                            }
                            Ok(None) => {
                                unit.eof_reached = true;
                                unit.parser = None;
                                break;
                            }
                            Err(e) => return Err(KoiError::Parse(e)),
                        }
                    }
                }

                let display_name = self
                    .units
                    .get(unit_id)
                    .map(|u| u.display_name.clone())
                    .unwrap_or_else(|| unit_id.to_string());
                Err(KoiError::LabelNotFound {
                    source_name: display_name,
                    label: label.clone(),
                })
            }
        }
    }

    fn resolve_target_and_entry(
        &mut self,
        target: SourceTarget,
        entry: &EntryPoint,
        allow_eof_pos: bool,
    ) -> Result<(SourceId, usize)> {
        match entry {
            EntryPoint::Start => {}
            EntryPoint::Position(_) if !self.cache_enabled => {
                return Err(KoiError::cache_required("jump to position"));
            }
            EntryPoint::Label(_) if !self.cache_enabled => {
                return Err(KoiError::cache_required("jump to label"));
            }
            _ => {}
        }

        let (unit_id, newly_created) = match target {
            SourceTarget::Current => {
                let frame = self.call_stack.last().ok_or_else(|| {
                    KoiError::runtime("No active source for SourceTarget::Current")
                })?;
                (frame.unit_id.clone(), false)
            }
            SourceTarget::Path(path) => {
                let current_logical = self.current_source().cloned();
                let resolved_id = self
                    .resolver
                    .resolve_id(&path, current_logical.as_ref())
                    .map_err(|e| match e {
                        KoiError::SourceResolve { .. } | KoiError::Io(_) => e,
                        other => KoiError::source_resolve(&path, other.to_string()),
                    })?;

                if self.cache_enabled && self.units.contains_key(&resolved_id) {
                    (resolved_id, false)
                } else {
                    let source = self.resolver.open(&resolved_id)?;
                    let display_name = resolved_id
                        .as_str()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| source.source_name());
                    let config = self.parser_config.clone().unwrap_or_default();
                    let parser = Parser::new(source, config);

                    let (unit_key, persistent) = if self.cache_enabled {
                        (resolved_id.clone(), true)
                    } else {
                        (self.alloc_anonymous_id(), false)
                    };

                    let unit = ScriptUnit {
                        id: unit_key.clone(),
                        resolved_id: Some(resolved_id),
                        display_name,
                        parser: Some(parser),
                        commands: Vec::new(),
                        labels: HashMap::new(),
                        labels_scanned_up_to: 0,
                        eof_reached: false,
                        persistent,
                    };
                    self.units.insert(unit_key.clone(), unit);
                    (unit_key, true)
                }
            }
            SourceTarget::Direct { source, name } => {
                let display_name = name.unwrap_or_else(|| source.source_name());
                let config = self.parser_config.clone().unwrap_or_default();
                let parser = Parser::new(source, config);
                let unit_key = self.alloc_anonymous_id();
                let unit = ScriptUnit {
                    id: unit_key.clone(),
                    resolved_id: None,
                    display_name,
                    parser: Some(parser),
                    commands: Vec::new(),
                    labels: HashMap::new(),
                    labels_scanned_up_to: 0,
                    eof_reached: false,
                    persistent: false,
                };
                self.units.insert(unit_key.clone(), unit);
                (unit_key, true)
            }
        };

        match self.resolve_entry_on_unit(&unit_id, entry, allow_eof_pos) {
            Ok(pos) => Ok((unit_id, pos)),
            Err(err) => {
                if newly_created {
                    self.cleanup_unit_if_unused(&unit_id);
                }
                Err(err)
            }
        }
    }

    /// Execute a command directly against the environment stack (top to bottom) synchronously.
    fn execute_command_internal(&mut self, cmd: &Command) -> DispatchResult {
        let name = cmd.name().to_string();
        let mut args = Vec::new();
        let mut kwargs = HashMap::new();
        for param in cmd.params() {
            match param {
                Parameter::Basic(v) => args.push(v.clone()),
                Parameter::Composite(k, v) => {
                    kwargs.insert(k.clone(), v.clone());
                }
            }
        }

        let prev_cmd = self.current_command.replace(cmd.clone());
        let ids: Vec<u64> = self.env_stack.iter().rev().map(|s| s.id).collect();
        let mut final_result = None;

        for id in ids {
            match self.invoke_slot_by_id(id, &name, &args, &kwargs) {
                Some(DispatchResult::Continue) => {
                    final_result = Some(DispatchResult::Continue);
                    break;
                }
                Some(DispatchResult::Error(KoiError::CommandNotFound { .. })) => continue,
                Some(other) => {
                    final_result = Some(other);
                    break;
                }
                None => continue,
            }
        }

        self.current_command = prev_cmd;

        if let Some(res) = final_result {
            return res;
        }

        if name == "@annotation" {
            return DispatchResult::Continue;
        }

        DispatchResult::Error(KoiError::command_not_found(name))
    }

    /// Execute a command directly against the environment stack (top to bottom) asynchronously.
    fn execute_command_internal_async<'a>(
        &'a mut self,
        cmd: &'a Command,
    ) -> BoxFuture<'a, DispatchResult> {
        Box::pin(async move {
            self.flush_pending_starts_async().await;

            let name = cmd.name().to_string();
            let mut args = Vec::new();
            let mut kwargs = HashMap::new();
            for param in cmd.params() {
                match param {
                    Parameter::Basic(v) => args.push(v.clone()),
                    Parameter::Composite(k, v) => {
                        kwargs.insert(k.clone(), v.clone());
                    }
                }
            }

            let prev_cmd = self.current_command.replace(cmd.clone());
            let ids: Vec<u64> = self.env_stack.iter().rev().map(|s| s.id).collect();
            let mut final_result = None;

            for id in ids {
                match self
                    .invoke_slot_by_id_async(id, &name, &args, &kwargs)
                    .await
                {
                    Some(DispatchResult::Continue) => {
                        final_result = Some(DispatchResult::Continue);
                        break;
                    }
                    Some(DispatchResult::Error(KoiError::CommandNotFound { .. })) => continue,
                    Some(other) => {
                        final_result = Some(other);
                        break;
                    }
                    None => continue,
                }
            }

            self.current_command = prev_cmd;

            if let Some(res) = final_result {
                return res;
            }

            if name == "@annotation" {
                return DispatchResult::Continue;
            }

            DispatchResult::Error(KoiError::command_not_found(name))
        })
    }

    fn dispatch(&mut self, cmd: &Command) -> DispatchResult {
        if self.middleware.is_empty() {
            return self.execute_command_internal(cmd);
        }
        let mws = self.middleware.clone();
        let next = Next {
            middlewares: &mws,
            index: 0,
        };
        next.run(self, cmd)
    }

    fn dispatch_async<'a>(&'a mut self, cmd: &'a Command) -> BoxFuture<'a, DispatchResult> {
        Box::pin(async move {
            self.flush_pending_starts_async().await;
            if self.middleware.is_empty() {
                return self.execute_command_internal_async(cmd).await;
            }
            let mws = self.middleware.clone();
            let next = AsyncNext {
                middlewares: &mws,
                index: 0,
            };
            next.run(self, cmd).await
        })
    }

    fn dispatch_args(
        &mut self,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, CompositeValue>,
    ) -> DispatchResult {
        let mut params: Vec<Parameter> = args.iter().cloned().map(Parameter::from).collect();
        for (k, v) in kwargs {
            params.push(Parameter::Composite(k.clone(), v.clone()));
        }
        let cmd = Command::new(name, params);
        self.dispatch(&cmd)
    }

    // --- Shared stepping & snapshot core ---

    fn clear_execution_state(&mut self) {
        while let Some(frame) = self.call_stack.pop() {
            self.cleanup_unit_if_unused(&frame.unit_id);
        }
        self.current_command = None;
        self.current_ast = None;
        self.suspended = false;
        self.resume_value = None;
    }

    fn finish_session(&mut self) {
        self.clear_execution_state();
        if self.session_active {
            self.session_active = false;
            self.end_lifecycle();
        }
    }

    async fn finish_session_async(&mut self) {
        self.clear_execution_state();
        if self.session_active {
            self.session_active = false;
            self.end_lifecycle_async().await;
        }
    }

    fn fetch_next_ast(&mut self) -> Result<FetchStep> {
        while let Some(frame) = self.call_stack.last() {
            let (unit_id, next_pos) = (frame.unit_id.clone(), frame.next_pos);

            let fetch_result: Result<Option<(AstCommand, usize)>> = {
                let unit = self
                    .units
                    .get_mut(&unit_id)
                    .ok_or_else(|| KoiError::runtime("Active script unit missing"))?;

                if self.cache_enabled && next_pos < unit.commands.len() {
                    Ok(Some((unit.commands[next_pos].clone(), next_pos)))
                } else if let Some(parser) = unit.parser.as_mut() {
                    match parser.next_ast() {
                        Ok(Some(ast)) => {
                            let exec_pos = if self.cache_enabled {
                                unit.commands.push(ast.clone());
                                unit.commands.len() - 1
                            } else {
                                next_pos
                            };
                            Ok(Some((ast, exec_pos)))
                        }
                        Ok(None) => {
                            unit.eof_reached = true;
                            unit.parser = None;
                            Ok(None)
                        }
                        Err(e) => Err(KoiError::Parse(e)),
                    }
                } else {
                    Ok(None)
                }
            };

            match fetch_result {
                Ok(Some((ast, exec_pos))) => {
                    if let Some(frame) = self.call_stack.last_mut() {
                        frame.current_pos = Some(exec_pos);
                        frame.next_pos = exec_pos + 1;
                        frame.current_location = Some(ast.location.clone());
                    }
                    self.current_ast = Some(ast.clone());
                    return Ok(FetchStep::Command { ast, exec_pos });
                }
                Ok(None) => {
                    if let Some(popped) = self.call_stack.pop() {
                        self.cleanup_unit_if_unused(&popped.unit_id);
                    }
                    continue;
                }
                Err(e) => return Err(e.with_context(self.call_stack(), None)),
            }
        }

        Ok(FetchStep::Finished)
    }

    fn apply_dispatch_result(
        &mut self,
        dispatch_res: DispatchResult,
        ast: &AstCommand,
        exec_pos: usize,
    ) -> Result<StepOutcome> {
        match dispatch_res {
            DispatchResult::Continue => Ok(StepOutcome::Stepped),
            DispatchResult::Yield(val) => {
                self.suspended = true;
                Ok(StepOutcome::Yielded(val))
            }
            DispatchResult::Jump { target, entry } => {
                let is_current = matches!(target, SourceTarget::Current);
                let (target_unit_id, target_pos) = self
                    .resolve_target_and_entry(target, &entry, false)
                    .map_err(|e| e.with_context(self.call_stack(), Some(ast)))?;
                if is_current {
                    if let Some(frame) = self.call_stack.last_mut() {
                        frame.next_pos = target_pos;
                    }
                } else {
                    if let Some(old_frame) = self.call_stack.pop() {
                        self.cleanup_unit_if_unused(&old_frame.unit_id);
                    }
                    self.call_stack.push(CallFrame {
                        unit_id: target_unit_id,
                        next_pos: target_pos,
                        current_pos: None,
                        current_location: None,
                    });
                }
                Ok(StepOutcome::Stepped)
            }
            DispatchResult::Call { target, entry } => {
                if self.max_call_depth > 0 && self.call_stack.len() >= self.max_call_depth {
                    return Err(KoiError::MaxCallDepthExceeded {
                        limit: self.max_call_depth,
                        stack: self.call_stack(),
                    });
                }
                let (target_unit_id, target_pos) = self
                    .resolve_target_and_entry(target, &entry, false)
                    .map_err(|e| e.with_context(self.call_stack(), Some(ast)))?;
                self.call_stack.push(CallFrame {
                    unit_id: target_unit_id,
                    next_pos: target_pos,
                    current_pos: None,
                    current_location: None,
                });
                Ok(StepOutcome::Stepped)
            }
            DispatchResult::Return => {
                if let Some(old_frame) = self.call_stack.pop() {
                    self.cleanup_unit_if_unused(&old_frame.unit_id);
                }
                Ok(StepOutcome::Stepped)
            }
            DispatchResult::Probe {
                mut strategy,
                offset,
                jump,
            } => {
                if !self.cache_enabled {
                    return Err(KoiError::cache_required(if jump {
                        "scan_and_jump"
                    } else {
                        "probe_until"
                    })
                    .with_context(self.call_stack(), Some(ast)));
                }
                let current_unit_id = self
                    .call_stack
                    .last()
                    .map(|f| f.unit_id.clone())
                    .ok_or_else(|| KoiError::runtime("No active call frame for probe"))?;
                let matched = self
                    .probe_unit(&current_unit_id, exec_pos + 1, &mut *strategy)
                    .map_err(|e| e.with_context(self.call_stack(), Some(ast)))?;
                match matched {
                    Some(matched_pos) => {
                        if jump {
                            let raw_target = (matched_pos as i64)
                                .checked_add(offset as i64)
                                .ok_or_else(|| {
                                    KoiError::runtime("Jump target position overflow")
                                        .with_context(self.call_stack(), Some(ast))
                                })?;
                            if raw_target < 0 {
                                return Err(KoiError::runtime(format!(
                                    "Jump target position {} cannot be negative",
                                    raw_target
                                ))
                                .with_context(self.call_stack(), Some(ast)));
                            }
                            let target_pos = raw_target as usize;
                            self.fill_unit_cache_to(&current_unit_id, target_pos)
                                .map_err(|e| e.with_context(self.call_stack(), Some(ast)))?;
                            let (len, eof) = {
                                let u = self.units.get(&current_unit_id).ok_or_else(|| {
                                    KoiError::runtime("Active script unit missing")
                                        .with_context(self.call_stack(), Some(ast))
                                })?;
                                (u.commands.len(), u.eof_reached)
                            };
                            let valid =
                                target_pos < len || (offset > 0 && eof && target_pos == len);
                            if !valid {
                                return Err(KoiError::PositionOutOfBounds {
                                    position: target_pos,
                                    len,
                                }
                                .with_context(self.call_stack(), Some(ast)));
                            }
                            if let Some(frame) = self.call_stack.last_mut() {
                                frame.next_pos = target_pos;
                            }
                        }
                    }
                    None => {
                        if jump {
                            return Err(KoiError::runtime("Jump target not found: end of input")
                                .with_context(self.call_stack(), Some(ast)));
                        }
                    }
                }
                Ok(StepOutcome::Stepped)
            }
            DispatchResult::Error(e) => Err(e.with_context(self.call_stack(), Some(ast))),
        }
    }

    // --- Stepping & Suspend/Resume API (Sync) ---

    /// Start a steppable synchronous script execution for `target` at `entry`.
    ///
    /// Fires `@start` on registered environments. Advance execution with [`Runtime::step`],
    /// [`Runtime::run_until_yield`], [`Runtime::resume`], or cancel with [`Runtime::abort`].
    pub fn start_target(&mut self, target: SourceTarget, entry: EntryPoint) -> Result<()> {
        if self.session_active || !self.call_stack.is_empty() {
            return Err(KoiError::runtime(
                "Execution already in progress; call abort() or use call()/jump() inside handlers",
            ));
        }

        let (unit_id, start_pos) = self.resolve_target_and_entry(target, &entry, false)?;
        self.call_stack.push(CallFrame {
            unit_id,
            next_pos: start_pos,
            current_pos: None,
            current_location: None,
        });
        self.session_active = true;
        self.suspended = false;
        self.resume_value = None;
        self.begin_lifecycle();
        Ok(())
    }

    /// Start a steppable synchronous execution from a script string.
    pub fn start_str(&mut self, source: &str) -> Result<()> {
        self.start_source(StringInputSource::new(source))
    }

    /// Start a steppable synchronous execution from any `Send + 'static` [`TextInputSource`].
    pub fn start_source<S>(&mut self, source: S) -> Result<()>
    where
        S: TextInputSource + Send + 'static,
    {
        self.start_target(SourceTarget::direct(source), EntryPoint::Start)
    }

    /// Start a steppable synchronous execution from a file path via the configured [`SourceResolver`].
    pub fn start_file<P>(&mut self, path: P) -> Result<()>
    where
        P: AsRef<Path>,
    {
        self.start_target(SourceTarget::from(path.as_ref()), EntryPoint::Start)
    }

    /// Advance an active script by a single command synchronously.
    ///
    /// Returns [`StepOutcome::Stepped`] after one command, [`StepOutcome::Yielded`] if a handler
    /// yielded control, or [`StepOutcome::Finished`] when the call stack is exhausted (firing `@end`).
    pub fn step(&mut self) -> Result<StepOutcome> {
        if !self.session_active && self.call_stack.is_empty() {
            return Ok(StepOutcome::Finished);
        }

        self.suspended = false;

        let (ast, exec_pos) = match self.fetch_next_ast() {
            Ok(FetchStep::Command { ast, exec_pos }) => (ast, exec_pos),
            Ok(FetchStep::Finished) => {
                self.finish_session();
                return Ok(StepOutcome::Finished);
            }
            Err(err) => {
                self.finish_session();
                return Err(err);
            }
        };

        let cmd = ast.to_command();
        let dispatch_res = self.dispatch(&cmd);
        match self.apply_dispatch_result(dispatch_res, &ast, exec_pos) {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                self.finish_session();
                Err(err)
            }
        }
    }

    /// Run an active script synchronously until it yields or finishes.
    pub fn run_until_yield(&mut self) -> Result<StepOutcome> {
        loop {
            match self.step()? {
                StepOutcome::Stepped => continue,
                outcome @ (StepOutcome::Yielded(_) | StepOutcome::Finished) => return Ok(outcome),
            }
        }
    }

    /// Resume a suspended execution synchronously until the next yield or finish.
    pub fn resume(&mut self) -> Result<StepOutcome> {
        self.run_until_yield()
    }

    /// Store `value` for the next handler (`take_resume_value()`) and resume synchronously.
    pub fn resume_with<T: Send + 'static>(&mut self, value: T) -> Result<StepOutcome> {
        self.resume_value = Some(YieldValue::new(value));
        self.run_until_yield()
    }

    /// Cancel any active or suspended execution, cleaning up frames and firing `@end`.
    pub fn abort(&mut self) {
        self.finish_session();
    }

    // --- Stepping & Suspend/Resume API (Async) ---

    /// Start a steppable asynchronous script execution for `target` at `entry`.
    pub async fn start_target_async(
        &mut self,
        target: SourceTarget,
        entry: EntryPoint,
    ) -> Result<()> {
        if self.session_active || !self.call_stack.is_empty() {
            return Err(KoiError::runtime(
                "Execution already in progress; call abort_async() or use call()/jump() inside handlers",
            ));
        }

        let (unit_id, start_pos) = self.resolve_target_and_entry(target, &entry, false)?;
        self.call_stack.push(CallFrame {
            unit_id,
            next_pos: start_pos,
            current_pos: None,
            current_location: None,
        });
        self.session_active = true;
        self.suspended = false;
        self.resume_value = None;
        self.begin_lifecycle_async().await;
        Ok(())
    }

    /// Start a steppable asynchronous execution from a script string.
    pub async fn start_str_async(&mut self, source: &str) -> Result<()> {
        self.start_source_async(StringInputSource::new(source))
            .await
    }

    /// Start a steppable asynchronous execution from any `Send + 'static` [`TextInputSource`].
    pub async fn start_source_async<S>(&mut self, source: S) -> Result<()>
    where
        S: TextInputSource + Send + 'static,
    {
        self.start_target_async(SourceTarget::direct(source), EntryPoint::Start)
            .await
    }

    /// Start a steppable asynchronous execution from a file path via the configured [`SourceResolver`].
    pub async fn start_file_async<P>(&mut self, path: P) -> Result<()>
    where
        P: AsRef<Path>,
    {
        self.start_target_async(SourceTarget::from(path.as_ref()), EntryPoint::Start)
            .await
    }

    /// Advance an active script by a single command asynchronously.
    ///
    /// Seamlessly dispatches both synchronous [`CommandHandler`] and asynchronous
    /// [`AsyncCommandHandler`] environments as well as async middlewares.
    pub async fn step_async(&mut self) -> Result<StepOutcome> {
        if !self.session_active && self.call_stack.is_empty() {
            return Ok(StepOutcome::Finished);
        }

        self.suspended = false;
        self.flush_pending_starts_async().await;

        let (ast, exec_pos) = match self.fetch_next_ast() {
            Ok(FetchStep::Command { ast, exec_pos }) => (ast, exec_pos),
            Ok(FetchStep::Finished) => {
                self.finish_session_async().await;
                return Ok(StepOutcome::Finished);
            }
            Err(err) => {
                self.finish_session_async().await;
                return Err(err);
            }
        };

        let cmd = ast.to_command();
        let dispatch_res = self.dispatch_async(&cmd).await;
        match self.apply_dispatch_result(dispatch_res, &ast, exec_pos) {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                self.finish_session_async().await;
                Err(err)
            }
        }
    }

    /// Run an active script asynchronously until it yields or finishes.
    pub async fn run_until_yield_async(&mut self) -> Result<StepOutcome> {
        loop {
            match self.step_async().await? {
                StepOutcome::Stepped => continue,
                outcome @ (StepOutcome::Yielded(_) | StepOutcome::Finished) => return Ok(outcome),
            }
        }
    }

    /// Resume a suspended execution asynchronously until the next yield or finish.
    pub async fn resume_async(&mut self) -> Result<StepOutcome> {
        self.run_until_yield_async().await
    }

    /// Store `value` for the next handler (`take_resume_value()`) and resume asynchronously.
    pub async fn resume_with_async<T: Send + 'static>(&mut self, value: T) -> Result<StepOutcome> {
        self.resume_value = Some(YieldValue::new(value));
        self.run_until_yield_async().await
    }

    /// Cancel any active or suspended execution asynchronously, cleaning up frames and awaiting `@end`.
    pub async fn abort_async(&mut self) {
        self.finish_session_async().await;
    }

    // --- Snapshot & Restore API ---

    fn snapshot_inner(&self, include_current: bool) -> Result<ExecutionSnapshot> {
        let mut frames = Vec::with_capacity(self.call_stack.len());
        let last_idx = self.call_stack.len().saturating_sub(1);

        for (idx, frame) in self.call_stack.iter().enumerate() {
            let unit = self
                .units
                .get(&frame.unit_id)
                .ok_or_else(|| KoiError::runtime("Active script unit missing during snapshot"))?;
            let logical_id = unit.resolved_id.as_ref().unwrap_or(&unit.id);
            let Some(source_str) = logical_id.as_str() else {
                return Err(KoiError::runtime(format!(
                    "Cannot snapshot execution containing anonymous source '{}'",
                    unit.display_name
                )));
            };
            let next_pos = if include_current && idx == last_idx {
                frame.current_pos.unwrap_or(frame.next_pos)
            } else {
                frame.next_pos
            };
            frames.push(FrameSnapshot {
                source_id: source_str.to_string(),
                next_pos,
            });
        }

        Ok(ExecutionSnapshot { frames })
    }

    /// Capture a serializable snapshot of the current call stack positioned at the next command to run.
    ///
    /// Suitable for saving right after a `Yield` or inside a `#save` handler so restoring continues
    /// at the command following the save point.
    pub fn snapshot(&self) -> Result<ExecutionSnapshot> {
        self.snapshot_inner(false)
    }

    /// Capture a serializable snapshot positioned at the top frame's currently executing command.
    ///
    /// Useful for visual novels or interactive dialogues where loading a save should re-display
    /// the current line/prompt.
    pub fn snapshot_at_current(&self) -> Result<ExecutionSnapshot> {
        self.snapshot_inner(true)
    }

    fn prepare_restore_frames(&mut self, snapshot: &ExecutionSnapshot) -> Result<Vec<CallFrame>> {
        if self.session_active || !self.call_stack.is_empty() {
            return Err(KoiError::runtime(
                "Execution already in progress; call abort() before restoring a snapshot",
            ));
        }

        let mut restored: Vec<CallFrame> = Vec::with_capacity(snapshot.frames.len());
        for frame_snap in &snapshot.frames {
            let entry = if frame_snap.next_pos == 0 {
                EntryPoint::Start
            } else {
                EntryPoint::Position(frame_snap.next_pos)
            };
            let (unit_id, pos) = match self.resolve_target_and_entry(
                SourceTarget::Path(frame_snap.source_id.clone()),
                &entry,
                true,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    for f in &restored {
                        self.cleanup_unit_if_unused(&f.unit_id);
                    }
                    return Err(err);
                }
            };
            restored.push(CallFrame {
                unit_id,
                next_pos: pos,
                current_pos: None,
                current_location: None,
            });
        }

        Ok(restored)
    }

    /// Restore execution state from a previously captured [`ExecutionSnapshot`] for synchronous stepping.
    pub fn restore(&mut self, snapshot: &ExecutionSnapshot) -> Result<()> {
        let frames = self.prepare_restore_frames(snapshot)?;
        if frames.is_empty() {
            return Ok(());
        }
        self.call_stack = frames;
        self.session_active = true;
        self.suspended = false;
        self.resume_value = None;
        self.begin_lifecycle();
        Ok(())
    }

    /// Restore execution state from a previously captured [`ExecutionSnapshot`] for asynchronous stepping.
    pub async fn restore_async(&mut self, snapshot: &ExecutionSnapshot) -> Result<()> {
        let frames = self.prepare_restore_frames(snapshot)?;
        if frames.is_empty() {
            return Ok(());
        }
        self.call_stack = frames;
        self.session_active = true;
        self.suspended = false;
        self.resume_value = None;
        self.begin_lifecycle_async().await;
        Ok(())
    }

    // --- Convenience blocking / full-run execution API ---

    /// Execute a target source starting at `entry` synchronously until completion.
    pub fn execute_target(&mut self, target: SourceTarget, entry: EntryPoint) -> Result<()> {
        self.start_target(target, entry)?;
        match self.run_until_yield()? {
            StepOutcome::Finished => Ok(()),
            StepOutcome::Yielded(_) => {
                self.abort();
                Err(KoiError::runtime(
                    "Script yielded during execute(); use start()/step()/run_until_yield() instead",
                ))
            }
            StepOutcome::Stepped => unreachable!(),
        }
    }

    /// Execute a KoiLang script from a string synchronously.
    pub fn execute_str(&mut self, source: &str) -> Result<()> {
        self.execute_source(StringInputSource::new(source))
    }

    /// Execute a KoiLang script from any `Send + 'static` [`TextInputSource`] synchronously.
    pub fn execute_source<S>(&mut self, source: S) -> Result<()>
    where
        S: TextInputSource + Send + 'static,
    {
        self.execute_target(SourceTarget::direct(source), EntryPoint::Start)
    }

    /// Execute a KoiLang script from any `Send + 'static` [`TextInputSource`] synchronously.
    pub fn execute<S>(&mut self, source: S) -> Result<()>
    where
        S: TextInputSource + Send + 'static,
    {
        self.execute_source(source)
    }

    /// Execute a KoiLang script from a file path via the configured [`SourceResolver`] synchronously.
    pub fn execute_file<P>(&mut self, path: P) -> Result<()>
    where
        P: AsRef<Path>,
    {
        self.execute_target(SourceTarget::from(path.as_ref()), EntryPoint::Start)
    }

    /// Execute a target source starting at `entry` asynchronously until completion.
    pub async fn execute_target_async(
        &mut self,
        target: SourceTarget,
        entry: EntryPoint,
    ) -> Result<()> {
        self.start_target_async(target, entry).await?;
        match self.run_until_yield_async().await? {
            StepOutcome::Finished => Ok(()),
            StepOutcome::Yielded(_) => {
                self.abort_async().await;
                Err(KoiError::runtime(
                    "Script yielded during execute_async(); use start_async()/step_async()/run_until_yield_async() instead",
                ))
            }
            StepOutcome::Stepped => unreachable!(),
        }
    }

    /// Execute a KoiLang script from a string asynchronously.
    pub async fn execute_str_async(&mut self, source: &str) -> Result<()> {
        self.execute_source_async(StringInputSource::new(source))
            .await
    }

    /// Execute a KoiLang script from any `Send + 'static` [`TextInputSource`] asynchronously.
    pub async fn execute_source_async<S>(&mut self, source: S) -> Result<()>
    where
        S: TextInputSource + Send + 'static,
    {
        self.execute_target_async(SourceTarget::direct(source), EntryPoint::Start)
            .await
    }

    /// Execute a KoiLang script from any `Send + 'static` [`TextInputSource`] asynchronously.
    pub async fn execute_async<S>(&mut self, source: S) -> Result<()>
    where
        S: TextInputSource + Send + 'static,
    {
        self.execute_source_async(source).await
    }

    /// Execute a KoiLang script from a file path via the configured [`SourceResolver`] asynchronously.
    pub async fn execute_file_async<P>(&mut self, path: P) -> Result<()>
    where
        P: AsRef<Path>,
    {
        self.execute_target_async(SourceTarget::from(path.as_ref()), EntryPoint::Start)
            .await
    }

    /// Return the number of environments currently on the environment stack.
    pub fn env_len(&self) -> usize {
        self.env_stack.len()
    }

    /// Return a read-only snapshot of non-borrowed synchronous environments on the stack.
    pub fn env_stack(&self) -> Vec<&dyn CommandHandler> {
        self.env_stack
            .iter()
            .filter_map(|s| match s.handler.as_ref() {
                Some(EnvHandler::Sync(h)) => Some(h.as_ref()),
                _ => None,
            })
            .collect()
    }

    /// Get the currently executing command.
    pub fn current_command(&self) -> Option<&Command> {
        self.current_command.as_ref()
    }

    /// Get the currently executing spanned [`AstCommand`] (with exact byte spans & line/col), if available.
    pub fn current_ast(&self) -> Option<&AstCommand> {
        self.current_ast.as_ref()
    }

    /// Execute a command programmatically through the runtime's synchronous middleware and dispatch chain.
    pub fn execute_command(
        &mut self,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, CompositeValue>,
    ) -> DispatchResult {
        self.dispatch_args(name, args, kwargs)
    }

    /// Execute a command programmatically through the runtime's asynchronous middleware and dispatch chain.
    pub async fn execute_command_async(
        &mut self,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, CompositeValue>,
    ) -> DispatchResult {
        let mut params: Vec<Parameter> = args.iter().cloned().map(Parameter::from).collect();
        for (k, v) in kwargs {
            params.push(Parameter::Composite(k.clone(), v.clone()));
        }
        let cmd = Command::new(name, params);
        self.dispatch_async(&cmd).await
    }

    /// Execute a pre-constructed `Command` object through the runtime's synchronous middleware and dispatch chain.
    pub fn execute_command_obj(&mut self, cmd: &Command) -> DispatchResult {
        self.dispatch(cmd)
    }

    /// Execute a pre-constructed `Command` object through the runtime's asynchronous middleware and dispatch chain.
    pub async fn execute_command_obj_async(&mut self, cmd: &Command) -> DispatchResult {
        self.dispatch_async(cmd).await
    }

    /// Execute a command directly on a specific environment by stack index.
    pub fn execute_on_environment(
        &mut self,
        index: usize,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, CompositeValue>,
    ) -> DispatchResult {
        let Some(slot_id) = self.env_stack.get(index).map(|s| s.id) else {
            return DispatchResult::Error(KoiError::runtime(format!(
                "Environment index {} out of bounds",
                index
            )));
        };

        let mut params: Vec<Parameter> = args.iter().cloned().map(Parameter::from).collect();
        for (k, v) in kwargs {
            params.push(Parameter::Composite(k.clone(), v.clone()));
        }
        let cmd = Command::new(name, params);
        let prev_cmd = self.current_command.replace(cmd);
        let res = self
            .invoke_slot_by_id(slot_id, name, args, kwargs)
            .unwrap_or_else(|| {
                DispatchResult::Error(KoiError::runtime(format!(
                    "Environment at index {} is currently borrowed",
                    index
                )))
            });
        self.current_command = prev_cmd;
        res
    }

    /// Create a command builder for fluent command construction.
    pub fn cmd(&mut self, name: &str) -> CommandBuilder<'_> {
        CommandBuilder {
            runtime: self,
            name: name.to_string(),
            args: Vec::new(),
            kwargs: HashMap::new(),
        }
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for constructing command executions.
pub struct CommandBuilder<'a> {
    runtime: &'a mut Runtime,
    name: String,
    args: Vec<Value>,
    kwargs: HashMap<String, CompositeValue>,
}

impl<'a> CommandBuilder<'a> {
    /// Add a positional argument.
    pub fn arg(mut self, value: impl Into<Value>) -> Self {
        self.args.push(value.into());
        self
    }

    /// Add a named/composite argument.
    pub fn kwarg(mut self, key: &str, value: impl Into<CompositeValue>) -> Self {
        self.kwargs.insert(key.to_string(), value.into());
        self
    }

    /// Execute the built command.
    pub fn execute(self) -> DispatchResult {
        self.runtime
            .execute_command(&self.name, &self.args, &self.kwargs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct TestEnv {
        commands: Arc<Mutex<Vec<String>>>,
    }

    impl TestEnv {
        fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
            let commands = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    commands: commands.clone(),
                },
                commands,
            )
        }
    }

    impl CommandHandler for TestEnv {
        fn handle_command(
            &mut self,
            name: &str,
            _args: &[Value],
            _kwargs: &HashMap<String, CompositeValue>,
            _runtime: &mut Runtime,
        ) -> DispatchResult {
            self.commands.lock().unwrap().push(name.to_string());
            DispatchResult::Continue
        }
    }

    #[test]
    fn test_runtime_new() {
        let runtime = Runtime::new();
        assert!(!runtime.is_cache_enabled());
        assert_eq!(runtime.current_position(), None);
        assert_eq!(runtime.current_source(), None);
        assert_eq!(runtime.max_call_depth(), DEFAULT_MAX_CALL_DEPTH);
    }

    #[test]
    fn test_env_stack() {
        let mut runtime = Runtime::new();
        let (env, _) = TestEnv::new();

        runtime.env_enter(Box::new(env));
        assert_eq!(runtime.env_len(), 1);
        assert_eq!(runtime.env_stack().len(), 1);

        runtime.env_exit();
        assert_eq!(runtime.env_len(), 0);
        assert_eq!(runtime.env_stack().len(), 0);
    }

    #[test]
    fn test_cache_enable_disable() {
        let mut runtime = Runtime::new();

        runtime.enable_cache();
        assert!(runtime.is_cache_enabled());

        runtime.disable_cache();
        assert!(!runtime.is_cache_enabled());
    }

    #[test]
    fn test_execute_command() {
        let mut runtime = Runtime::new();
        let (env, commands) = TestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("test", &[], &HashMap::new()),
            DispatchResult::Continue
        ));
        assert_eq!(commands.lock().unwrap().len(), 1);
    }

    #[test]
    fn test_execute_on_environment() {
        let mut runtime = Runtime::new();
        let (env, commands) = TestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_on_environment(0, "test", &[], &HashMap::new()),
            DispatchResult::Continue
        ));
        assert_eq!(commands.lock().unwrap().len(), 1);
    }

    #[test]
    fn test_command_builder_with_composite_kwargs() {
        let mut runtime = Runtime::new();
        let received = Arc::new(Mutex::new(HashMap::<String, CompositeValue>::new()));

        struct CaptureEnv(Arc<Mutex<HashMap<String, CompositeValue>>>);
        impl CommandHandler for CaptureEnv {
            fn handle_command(
                &mut self,
                _name: &str,
                _args: &[Value],
                kwargs: &HashMap<String, CompositeValue>,
                _runtime: &mut Runtime,
            ) -> DispatchResult {
                *self.0.lock().unwrap() = kwargs.clone();
                DispatchResult::Continue
            }
        }

        runtime.env_enter(Box::new(CaptureEnv(received.clone())));

        let result = runtime
            .cmd("test")
            .arg("arg1")
            .arg(42)
            .kwarg("key", "value")
            .kwarg("tags", vec!["a", "b"])
            .execute();
        assert!(matches!(result, DispatchResult::Continue));

        let map = received.lock().unwrap();
        assert_eq!(
            map.get("key"),
            Some(&CompositeValue::Single(Value::String("value".into())))
        );
        assert_eq!(
            map.get("tags"),
            Some(&CompositeValue::List(vec!["a".into(), "b".into()]))
        );
    }

    #[test]
    fn test_middleware_chain_modify_and_short_circuit() {
        let mut runtime = Runtime::new();
        let log = Arc::new(Mutex::new(Vec::<String>::new()));

        struct LogEnv(Arc<Mutex<Vec<String>>>);
        impl CommandHandler for LogEnv {
            fn handle_command(
                &mut self,
                name: &str,
                _args: &[Value],
                _kwargs: &HashMap<String, CompositeValue>,
                _runtime: &mut Runtime,
            ) -> DispatchResult {
                self.0.lock().unwrap().push(format!("env:{name}"));
                DispatchResult::Continue
            }
        }
        runtime.env_enter(Box::new(LogEnv(log.clone())));

        let log1 = log.clone();
        runtime.add_middleware(move |rt, cmd, next| {
            log1.lock()
                .unwrap()
                .push(format!("mw1:before:{}", cmd.name()));
            let res = next.run(rt, cmd);
            log1.lock()
                .unwrap()
                .push(format!("mw1:after:{}", cmd.name()));
            res
        });

        let log2 = log.clone();
        runtime.add_middleware(move |rt, cmd, next| {
            if cmd.name() == "skip" {
                log2.lock().unwrap().push("mw2:skipped".into());
                return DispatchResult::Continue;
            }
            if cmd.name() == "alias" {
                let replaced = Command::new("real", cmd.params().to_vec());
                return next.run(rt, &replaced);
            }
            next.run(rt, cmd)
        });

        runtime.execute_str("#alias\n#skip\n").unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "env:@start",
                "mw1:before:alias",
                "env:real",
                "mw1:after:alias",
                "mw1:before:skip",
                "mw2:skipped",
                "mw1:after:skip",
                "env:@end",
            ]
        );
    }

    #[test]
    fn test_safe_env_enter_and_self_exit_inside_handler() {
        let mut runtime = Runtime::new();
        let log = Arc::new(Mutex::new(Vec::<String>::new()));

        struct ChildEnv(Arc<Mutex<Vec<String>>>);
        impl CommandHandler for ChildEnv {
            fn handle_command(
                &mut self,
                name: &str,
                _args: &[Value],
                _kwargs: &HashMap<String, CompositeValue>,
                runtime: &mut Runtime,
            ) -> DispatchResult {
                self.0.lock().unwrap().push(format!("child:{name}"));
                if name == "leave" {
                    runtime.env_exit();
                }
                DispatchResult::Continue
            }
        }

        struct ParentEnv(Arc<Mutex<Vec<String>>>);
        impl CommandHandler for ParentEnv {
            fn handle_command(
                &mut self,
                name: &str,
                _args: &[Value],
                _kwargs: &HashMap<String, CompositeValue>,
                runtime: &mut Runtime,
            ) -> DispatchResult {
                self.0.lock().unwrap().push(format!("parent:{name}"));
                if name == "spawn" {
                    // Push multiple environments to force Vec reallocation while parent is executing.
                    for _ in 0..8 {
                        runtime.env_enter(Box::new(ChildEnv(self.0.clone())));
                    }
                    for _ in 0..7 {
                        runtime.env_exit();
                    }
                }
                DispatchResult::Continue
            }
        }

        runtime.env_enter(Box::new(ParentEnv(log.clone())));
        runtime
            .execute_str("#spawn\n#ping\n#leave\n#after\n")
            .unwrap();

        let entries = log.lock().unwrap();
        assert!(entries.contains(&"parent:spawn".to_string()));
        assert!(entries.contains(&"child:ping".to_string()));
        assert!(entries.contains(&"child:leave".to_string()));
        assert!(entries.contains(&"child:@end".to_string()));
        assert!(entries.contains(&"parent:after".to_string()));
        assert_eq!(entries.last().map(String::as_str), Some("parent:@end"));
    }

    #[test]
    fn test_run_session_shares_single_lifecycle() {
        let mut runtime = Runtime::new();
        let (env, commands) = TestEnv::new();
        runtime.env_enter(Box::new(env));

        runtime
            .run_session(|rt| -> Result<()> {
                rt.execute_str("#first")?;
                rt.execute_str("#second")?;
                Ok(())
            })
            .unwrap();

        assert_eq!(
            *commands.lock().unwrap(),
            vec!["@start", "first", "second", "@end"]
        );
    }

    #[test]
    fn test_get_writer_inherits_command_threshold() {
        let cfg = ParserConfig {
            command_threshold: 2,
            ..Default::default()
        };
        let runtime = Runtime::with_config(cfg);
        let mut buf = Vec::new();
        {
            let mut writer = runtime.get_writer(&mut buf, None).unwrap();
            writer.command("hello", &[], &HashMap::new()).unwrap();
        }
        assert_eq!(String::from_utf8(buf).unwrap(), "##hello\n");
    }

    #[test]
    fn test_execute_with_source() {
        let mut runtime = Runtime::new();
        let (env, commands) = TestEnv::new();
        runtime.env_enter(Box::new(env));

        let source = StringInputSource::new("#test_command\n#another_command");
        runtime.execute(source).unwrap();

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 4);
        assert_eq!(cmds[0], "@start");
        assert_eq!(cmds[1], "test_command");
        assert_eq!(cmds[2], "another_command");
        assert_eq!(cmds[3], "@end");
    }

    #[test]
    fn test_execute_command_obj() {
        let mut runtime = Runtime::new();
        let (env, commands) = TestEnv::new();
        runtime.env_enter(Box::new(env));

        let cmd = Command::new("direct_command", vec![]);
        assert!(matches!(
            runtime.execute_command_obj(&cmd),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "direct_command");
    }

    #[test]
    fn test_execute_file() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut runtime = Runtime::new();
        let (env, commands) = TestEnv::new();
        runtime.env_enter(Box::new(env));

        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(temp_file, "#file_command").unwrap();
        writeln!(temp_file, "#second_command").unwrap();

        runtime.execute_file(temp_file.path()).unwrap();

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 4);
        assert_eq!(cmds[0], "@start");
        assert_eq!(cmds[1], "file_command");
        assert_eq!(cmds[2], "second_command");
        assert_eq!(cmds[3], "@end");
    }
}
