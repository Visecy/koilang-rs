//! Runtime module for KoiLang execution.
//!
//! This module provides the [`Runtime`] struct which orchestrates KoiLang script execution,
//! including environment stack management, middleware support, per-source unit caching,
//! and unified single-file / multi-file control flow (`call`, `jump`, `ret`, `probe`).

use crate::error::{DispatchResult, KoiError, Result};
use crate::handler::CommandHandler;
use crate::source::{
    CallFrame, CallFrameInfo, EntryPoint, FileSourceResolver, ScriptUnit, SourceId, SourceResolver,
    SourceTarget,
};
use koicore::command::{Command, Value};
use koicore::parser::{Parser, ParserConfig, StringInputSource, TextInputSource};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Type alias for middleware functions.
pub type MiddlewareFn =
    dyn Fn(&Runtime, &Command, &dyn Fn(&Command) -> Result<()>) -> Result<()>;

/// Type alias for a runtime-level label extractor callback.
pub type LabelExtractorFn = dyn Fn(&Command) -> Option<String> + Send + 'static;

/// Default maximum call stack depth (guards against circular `#include`).
pub const DEFAULT_MAX_CALL_DEPTH: usize = 64;

/// Runtime for executing KoiLang scripts across one or multiple files/sources.
pub struct Runtime {
    /// Stack of environments for command handling (orthogonal to `call_stack`).
    env_stack: Vec<Box<dyn CommandHandler>>,

    /// Middleware chain.
    middleware: Vec<Box<MiddlewareFn>>,

    /// Parser configuration.
    parser_config: Option<ParserConfig>,

    /// Currently executing command (for context).
    current_command: Option<Command>,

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

    /// Explicit execution frame stack driven by the trampoline loop.
    call_stack: Vec<CallFrame>,

    /// Session depth for lifecycle management (`@start` / `@end`).
    lifecycle_depth: usize,
}

impl Runtime {
    /// Create a new runtime with default settings (`FileSourceResolver`, cache disabled).
    pub fn new() -> Self {
        Self {
            env_stack: Vec::new(),
            middleware: Vec::new(),
            parser_config: None,
            current_command: None,
            resolver: Box::new(FileSourceResolver),
            label_extractor: None,
            cache_enabled: false,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            next_anon_id: 1,
            units: HashMap::new(),
            call_stack: Vec::new(),
            lifecycle_depth: 0,
        }
    }

    /// Create a new runtime with parser configuration.
    pub fn with_config(config: ParserConfig) -> Self {
        let mut runtime = Self::new();
        runtime.parser_config = Some(config);
        runtime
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
        let active_ids: HashSet<SourceId> = self
            .call_stack
            .iter()
            .map(|f| f.unit_id.clone())
            .collect();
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
        self.jump(
            SourceTarget::Current,
            EntryPoint::Label(label.to_string()),
        )
    }

    /// Return early from the current call frame (e.g. `#return`).
    pub fn ret(&self) -> DispatchResult {
        DispatchResult::Return
    }

    /// Scan forward in the current unit and jump to the first command matching `strategy`.
    pub fn scan_and_jump<F>(&self, strategy: F, offset: i32) -> DispatchResult
    where
        F: FnMut(&Command, usize) -> bool + 'static,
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
        F: FnMut(&Command, usize) -> bool + 'static,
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
                } else if depth == 1 {
                    if let Some(ref alt) = alternative {
                        if name == alt {
                            return true;
                        }
                    }
                }
                false
            },
            offset,
        )
    }

    /// Enter an environment (push to stack).
    ///
    /// Dispatches `@start` to the new environment if inside an active session.
    pub fn env_enter(&mut self, env: Box<dyn CommandHandler>) {
        self.env_stack.push(env);

        if self.lifecycle_depth > 0 {
            let runtime_ptr = self as *mut Runtime;
            if let Some(top_env) = self.env_stack.last_mut() {
                let runtime_ref = unsafe { &mut *runtime_ptr };
                let _ = top_env.handle_command("@start", &[], &HashMap::new(), runtime_ref);
            }
        }
    }

    /// Exit the current environment (pop from stack).
    ///
    /// Dispatches `@end` before removing the environment if inside an active session.
    pub fn env_exit(&mut self) {
        if let Some(mut env) = self.env_stack.pop() {
            if self.lifecycle_depth > 0 {
                let _ = env.handle_command("@end", &[], &HashMap::new(), self);
            }
        }
    }

    /// Add middleware to the chain.
    pub fn add_middleware<F>(&mut self, middleware: F)
    where
        F: Fn(&Runtime, &Command, &dyn Fn(&Command) -> Result<()>) -> Result<()> + 'static,
    {
        self.middleware.push(Box::new(middleware));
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
            match parser.next_command() {
                Ok(Some(cmd)) => unit.commands.push(cmd),
                Ok(None) => {
                    unit.eof_reached = true;
                    unit.parser = None;
                    break;
                }
                Err(e) => return Err(KoiError::Parse(*e)),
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
                if strategy(&unit.commands[pos], pos) {
                    return Ok(Some(pos));
                }
                pos += 1;
                continue;
            }

            let Some(parser) = unit.parser.as_mut() else {
                unit.eof_reached = true;
                return Ok(None);
            };

            match parser.next_command() {
                Ok(Some(cmd)) => {
                    unit.commands.push(cmd);
                    if strategy(&unit.commands[pos], pos) {
                        return Ok(Some(pos));
                    }
                    pos += 1;
                }
                Ok(None) => {
                    unit.eof_reached = true;
                    unit.parser = None;
                    return Ok(None);
                }
                Err(e) => return Err(KoiError::Parse(*e)),
            }
        }
    }

    fn resolve_entry_on_unit(&mut self, unit_id: &SourceId, entry: &EntryPoint) -> Result<usize> {
        match entry {
            EntryPoint::Start => Ok(0),
            EntryPoint::Position(pos) => {
                if !self.cache_enabled {
                    return Err(KoiError::cache_required("jump to position"));
                }
                self.fill_unit_cache_to(unit_id, *pos)?;
                let len = self
                    .units
                    .get(unit_id)
                    .map(|u| u.commands.len())
                    .unwrap_or(0);
                if *pos >= len {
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

                    // Scan any already-cached commands that haven't been inspected yet.
                    while unit.labels_scanned_up_to < unit.commands.len() {
                        let idx = unit.labels_scanned_up_to;
                        unit.labels_scanned_up_to += 1;
                        if let Some(found) = extractor(&unit.commands[idx]) {
                            unit.labels.entry(found.clone()).or_insert(idx);
                            if found == *label {
                                return Ok(idx);
                            }
                        }
                    }

                    // Lazily pull from parser until the target label is found or EOF.
                    loop {
                        let Some(parser) = unit.parser.as_mut() else {
                            unit.eof_reached = true;
                            break;
                        };
                        match parser.next_command() {
                            Ok(Some(cmd)) => {
                                let idx = unit.commands.len();
                                let found = extractor(&cmd);
                                unit.commands.push(cmd);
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
                            Err(e) => return Err(KoiError::Parse(*e)),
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
    ) -> Result<(SourceId, usize)> {
        // Fail fast on cache requirements before opening files.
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

        match self.resolve_entry_on_unit(&unit_id, entry) {
            Ok(pos) => Ok((unit_id, pos)),
            Err(err) => {
                if newly_created {
                    self.cleanup_unit_if_unused(&unit_id);
                }
                Err(err)
            }
        }
    }

    /// Execute a command, searching the environment stack top to bottom.
    fn execute_command_internal(&mut self, cmd: &Command) -> DispatchResult {
        let name = cmd.name();
        let args: Vec<Value> = cmd
            .params()
            .iter()
            .filter_map(|p| match p {
                koicore::command::Parameter::Basic(v) => Some(v.clone()),
                _ => None,
            })
            .collect();
        let kwargs = HashMap::new(); // TODO: Parse named parameters

        let runtime_ptr = self as *mut Runtime;
        for env in self.env_stack.iter_mut().rev() {
            // SAFETY: We pass &mut Runtime to one handler at a time; handlers must not
            // invalidate the slice being iterated.
            let runtime_ref = unsafe { &mut *runtime_ptr };
            match env.handle_command(&name, &args, &kwargs, runtime_ref) {
                DispatchResult::Continue => return DispatchResult::Continue,
                DispatchResult::Error(KoiError::CommandNotFound { .. }) => continue,
                other => return other,
            }
        }

        if name == "@annotation" {
            return DispatchResult::Continue;
        }

        DispatchResult::Error(KoiError::command_not_found(name))
    }

    fn dispatch(&mut self, cmd: &Command) -> DispatchResult {
        self.execute_command_internal(cmd)
    }

    fn dispatch_args(
        &mut self,
        name: &str,
        args: &[Value],
        _kwargs: &HashMap<String, Value>,
    ) -> DispatchResult {
        use koicore::command::Parameter;
        let params: Vec<Parameter> = args.iter().cloned().map(Parameter::from).collect();
        let cmd = Command::new(name, params);
        self.execute_command_internal(&cmd)
    }

    /// Execute a target source starting at `entry` via the single-level trampoline loop.
    pub fn execute_target(&mut self, target: SourceTarget, entry: EntryPoint) -> Result<()> {
        if !self.call_stack.is_empty() {
            return Err(KoiError::runtime(
                "Execution already in progress; use call() or jump() inside handlers",
            ));
        }

        let is_outermost = self.lifecycle_depth == 0;
        self.lifecycle_depth += 1;

        if is_outermost {
            let runtime_ptr = self as *mut Runtime;
            for env in self.env_stack.iter_mut() {
                let runtime_ref = unsafe { &mut *runtime_ptr };
                let _ = env.handle_command("@start", &[], &HashMap::new(), runtime_ref);
            }
        }

        let result = match self.resolve_target_and_entry(target, &entry) {
            Ok((unit_id, start_pos)) => {
                self.call_stack.push(CallFrame {
                    unit_id,
                    next_pos: start_pos,
                    current_pos: None,
                });
                let loop_result = self.trampoline_loop();
                while let Some(frame) = self.call_stack.pop() {
                    self.cleanup_unit_if_unused(&frame.unit_id);
                }
                self.current_command = None;
                loop_result
            }
            Err(err) => Err(err),
        };

        self.lifecycle_depth -= 1;

        if is_outermost {
            let runtime_ptr = self as *mut Runtime;
            for env in self.env_stack.iter_mut().rev() {
                let runtime_ref = unsafe { &mut *runtime_ptr };
                let _ = env.handle_command("@end", &[], &HashMap::new(), runtime_ref);
            }
        }

        result
    }

    /// Single-level trampoline execution loop driving `call_stack`.
    fn trampoline_loop(&mut self) -> Result<()> {
        loop {
            let (unit_id, next_pos) = match self.call_stack.last() {
                Some(frame) => (frame.unit_id.clone(), frame.next_pos),
                None => break,
            };

            let fetch_result: Result<Option<(Command, usize)>> = {
                let unit = self
                    .units
                    .get_mut(&unit_id)
                    .ok_or_else(|| KoiError::runtime("Active script unit missing"))?;

                if self.cache_enabled && next_pos < unit.commands.len() {
                    Ok(Some((unit.commands[next_pos].clone(), next_pos)))
                } else if let Some(parser) = unit.parser.as_mut() {
                    match parser.next_command() {
                        Ok(Some(cmd)) => {
                            let exec_pos = if self.cache_enabled {
                                unit.commands.push(cmd.clone());
                                unit.commands.len() - 1
                            } else {
                                next_pos
                            };
                            Ok(Some((cmd, exec_pos)))
                        }
                        Ok(None) => {
                            unit.eof_reached = true;
                            unit.parser = None;
                            Ok(None)
                        }
                        Err(e) => Err(KoiError::Parse(*e)),
                    }
                } else {
                    Ok(None)
                }
            };

            let (cmd, exec_pos) = match fetch_result {
                Ok(Some(pair)) => pair,
                Ok(None) => {
                    if let Some(popped) = self.call_stack.pop() {
                        self.cleanup_unit_if_unused(&popped.unit_id);
                    }
                    continue;
                }
                Err(e) => return Err(e.with_trace(self.call_stack())),
            };

            if let Some(frame) = self.call_stack.last_mut() {
                frame.current_pos = Some(exec_pos);
                frame.next_pos = exec_pos + 1;
            }
            self.current_command = Some(cmd.clone());

            match self.dispatch(&cmd) {
                DispatchResult::Continue => {}
                DispatchResult::Jump { target, entry } => {
                    let is_current = matches!(target, SourceTarget::Current);
                    let (target_unit_id, target_pos) = self
                        .resolve_target_and_entry(target, &entry)
                        .map_err(|e| e.with_trace(self.call_stack()))?;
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
                        });
                    }
                }
                DispatchResult::Call { target, entry } => {
                    if self.max_call_depth > 0 && self.call_stack.len() >= self.max_call_depth {
                        return Err(KoiError::MaxCallDepthExceeded {
                            limit: self.max_call_depth,
                            stack: self.call_stack(),
                        });
                    }
                    let (target_unit_id, target_pos) = self
                        .resolve_target_and_entry(target, &entry)
                        .map_err(|e| e.with_trace(self.call_stack()))?;
                    self.call_stack.push(CallFrame {
                        unit_id: target_unit_id,
                        next_pos: target_pos,
                        current_pos: None,
                    });
                }
                DispatchResult::Return => {
                    if let Some(old_frame) = self.call_stack.pop() {
                        self.cleanup_unit_if_unused(&old_frame.unit_id);
                    }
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
                        .with_trace(self.call_stack()));
                    }
                    let current_unit_id = self
                        .call_stack
                        .last()
                        .map(|f| f.unit_id.clone())
                        .ok_or_else(|| KoiError::runtime("No active call frame for probe"))?;
                    let matched = self
                        .probe_unit(&current_unit_id, exec_pos + 1, &mut *strategy)
                        .map_err(|e| e.with_trace(self.call_stack()))?;
                    match matched {
                        Some(matched_pos) => {
                            if jump {
                                let raw_target = matched_pos as i64 + offset as i64;
                                if raw_target < 0 {
                                    return Err(KoiError::runtime(format!(
                                        "Jump target position {} cannot be negative",
                                        raw_target
                                    ))
                                    .with_trace(self.call_stack()));
                                }
                                let target_pos = raw_target as usize;
                                self.fill_unit_cache_to(&current_unit_id, target_pos)
                                    .map_err(|e| e.with_trace(self.call_stack()))?;
                                let (len, eof) = {
                                    let u = self.units.get(&current_unit_id).unwrap();
                                    (u.commands.len(), u.eof_reached)
                                };
                                let valid =
                                    target_pos < len || (offset > 0 && eof && target_pos == len);
                                if !valid {
                                    return Err(KoiError::PositionOutOfBounds {
                                        position: target_pos,
                                        len,
                                    }
                                    .with_trace(self.call_stack()));
                                }
                                if let Some(frame) = self.call_stack.last_mut() {
                                    frame.next_pos = target_pos;
                                }
                            }
                        }
                        None => {
                            if jump {
                                return Err(KoiError::runtime(
                                    "Jump target not found: end of input",
                                )
                                .with_trace(self.call_stack()));
                            }
                        }
                    }
                }
                DispatchResult::Error(e) => return Err(e.with_trace(self.call_stack())),
            }
        }

        Ok(())
    }

    /// Execute a KoiLang script from a string.
    pub fn execute_str(&mut self, source: &str) -> Result<()> {
        self.execute_source(StringInputSource::new(source))
    }

    /// Execute a KoiLang script from any `'static` [`TextInputSource`].
    pub fn execute_source<S>(&mut self, source: S) -> Result<()>
    where
        S: TextInputSource + 'static,
    {
        self.execute_target(SourceTarget::direct(source), EntryPoint::Start)
    }

    /// Execute a KoiLang script from any `'static` [`TextInputSource`].
    pub fn execute<S>(&mut self, source: S) -> Result<()>
    where
        S: TextInputSource + 'static,
    {
        self.execute_source(source)
    }

    /// Execute a KoiLang script from a file path via the configured [`SourceResolver`].
    pub fn execute_file<P>(&mut self, path: P) -> Result<()>
    where
        P: AsRef<Path>,
    {
        self.execute_target(SourceTarget::from(path.as_ref()), EntryPoint::Start)
    }

    /// Get a reference to the environment stack.
    pub fn env_stack(&self) -> &[Box<dyn CommandHandler>] {
        &self.env_stack
    }

    /// Get a mutable reference to the environment stack.
    pub fn env_stack_mut(&mut self) -> &mut Vec<Box<dyn CommandHandler>> {
        &mut self.env_stack
    }

    /// Get the currently executing command.
    pub fn current_command(&self) -> Option<&Command> {
        self.current_command.as_ref()
    }

    /// Execute a command programmatically through the runtime's dispatch chain.
    pub fn execute_command(
        &mut self,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, Value>,
    ) -> DispatchResult {
        self.dispatch_args(name, args, kwargs)
    }

    /// Execute a pre-constructed `Command` object through the runtime's dispatch chain.
    pub fn execute_command_obj(&mut self, cmd: &Command) -> DispatchResult {
        self.dispatch(cmd)
    }

    /// Execute a command directly on a specific environment.
    pub fn execute_on_environment(
        &mut self,
        index: usize,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, Value>,
    ) -> DispatchResult {
        if index >= self.env_stack.len() {
            return DispatchResult::Error(KoiError::runtime(format!(
                "Environment index {} out of bounds",
                index
            )));
        }

        let runtime_ptr = self as *mut Runtime;
        let env = &mut self.env_stack[index];
        let runtime_ref = unsafe { &mut *runtime_ptr };
        env.handle_command(name, args, kwargs, runtime_ref)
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
    kwargs: HashMap<String, Value>,
}

impl<'a> CommandBuilder<'a> {
    /// Add a positional argument.
    pub fn arg(mut self, value: impl Into<Value>) -> Self {
        self.args.push(value.into());
        self
    }

    /// Add a named argument.
    pub fn kwarg(mut self, key: &str, value: impl Into<Value>) -> Self {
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
            _kwargs: &HashMap<String, Value>,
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
        assert_eq!(runtime.env_stack().len(), 1);

        runtime.env_exit();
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
    fn test_command_builder() {
        let mut runtime = Runtime::new();
        let (env, commands) = TestEnv::new();
        runtime.env_enter(Box::new(env));

        let result = runtime
            .cmd("test")
            .arg("arg1")
            .arg(42)
            .kwarg("key", "value")
            .execute();
        assert!(matches!(result, DispatchResult::Continue));

        assert_eq!(commands.lock().unwrap().len(), 1);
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
