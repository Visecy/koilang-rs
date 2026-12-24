# Phase A: Rust/Python Wrapper Parity & Bug Fixes Design

**Date:** 2026-12-25
**Scope:** `koilang-rs` and `koilang-py`

## Goals

Align high-level wrapper ergonomics, parameter handling, middleware, lifecycle semantics, and writer features across `koilang-rs` and `koilang-py`, while eliminating existing bugs, `unsafe` UB hazards, and clippy warnings.

## Rust (`koilang-rs`) Design

### 1. Core Alignment & Error Cleanup
- Upgrade `koicore` dependency from `0.2.2` to `0.2.4` (matching `koilang-py`).
- Re-export `CompositeValue`, `ParamFormatSelector`, and `Next` from `koilang`.
- Box `koicore::parser::ParseError` inside `KoiError::Parse(Box<ParseError>)` (with `From<ParseError>` and `From<Box<ParseError>>`) to eliminate `clippy::result_large_err`.
- Ensure the workspace passes `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all -- --check`.

### 2. Full `kwargs` / `CompositeValue` Support
- Update `CommandHandler::handle_command`:
  ```rust
  fn handle_command(
      &mut self,
      name: &str,
      args: &[Value],
      kwargs: &HashMap<String, CompositeValue>,
      runtime: &mut Runtime,
  ) -> DispatchResult;
  ```
- `Runtime::execute_command_internal` splits `Command::params()` into:
  - `Parameter::Basic(v)` -> `args: Vec<Value>`
  - `Parameter::Composite(k, v)` -> `kwargs: HashMap<String, CompositeValue>`
- Update `Runtime::execute_command`, `Runtime::execute_on_environment`, and `CommandBuilder::kwarg` to accept `CompositeValue` / `impl Into<CompositeValue>`.

### 3. Enhanced `#[command_handler]` Macro
- Provide extraction helpers in `koilang::__private` so generated code references `#koi::*` without requiring callers to import `koicore`.
- Parameter binding rules (Python-like ergonomics):
  - **Context injection**: `&mut Runtime` and `&Command` (bound at any parameter position; excluded from positional index counting).
  - **Positional + keyword fallback**: Standard typed parameters (`String`, `&str`, `i32`, `i64`, `usize`, `f32`, `f64`, `bool`, `Value`) read `args[pos_idx]` first, falling back to `kwargs[param_name]` (`CompositeValue::Single`) if absent. Missing required arguments return a runtime error instead of silent defaults.
  - **Optional parameters**: `Option<T>` follows the same lookup rules and returns `None` when absent; type mismatch when present still returns an error.
  - **Composite parameters**: `Vec<T>` (without `#[rest]`), `HashMap<String, T>`, and `CompositeValue` (plus `Option<...>` wrappers) bind from `kwargs[param_name]`.
  - **Parameter attributes** (stripped from the emitted `impl` method signature):
    - `#[kwarg]` / `#[kwarg(name = "alias")]`: bind strictly from `kwargs`, consuming no positional slot.
    - `#[rest]`: on `Vec<T>` or `&[Value]`, collects all remaining positional arguments from the current positional index onward.
  - **Extra positional argument validation**: Commands without `#[rest]` reject excess positional arguments with a runtime error.
  - **Fallback handler**: `#[command(fallback)]` emits the `_ =>` match arm and supports injecting `name: &str` / `String`, `args: &[Value]`, `kwargs: &HashMap<String, CompositeValue>`, `cmd: &Command`, and `runtime: &mut Runtime`.

### 4. Working Middleware Chain & Safe `env_stack`
- Update `MiddlewareFn` to work with `DispatchResult` and `&mut Runtime`:
  ```rust
  pub type MiddlewareFn =
      dyn Fn(&mut Runtime, &Command, Next<'_>) -> DispatchResult + Send + Sync + 'static;
  ```
  Stored as `Vec<Arc<MiddlewareFn>>`. `dispatch()` clones the small `Arc` vec and runs `Next::run(runtime, cmd)`, enabling logging, command replacement, and short-circuiting any `DispatchResult`.
- Replace raw-pointer `unsafe` iteration of `env_stack` with an ID-tracked slot stack (`Vec<EnvSlot>` where `EnvSlot { id: u64, handler: Option<Box<dyn CommandHandler>>, pending_end: bool }`). Each dispatch temporarily `take()`s the handler, invokes it safely with `&mut Runtime`, and restores it by `id`. If a handler calls `env_enter` (potentially reallocating the `Vec`) or `env_exit` (popping its own slot), execution remains memory-safe and dispatches `@end` cleanly upon return if popped during an active session.
- Ensure `current_command()` is saved/restored around every command execution (including programmatic `execute_command` / `execute_command_obj` / `execute_on_environment`).
- Add `Runtime::run_session<F, R>(&mut self, f: F) -> R` for grouping multiple executions under a single `@start` / `@end` lifecycle.

### 5. `Writer` Completion
- Implement real `Writer::flush()` via `self.core_writer.as_mut().flush()`.
- Add `Writer::get_indent(&self) -> usize`.
- Add `Writer::options_scope(&mut self, options, targets, f)` pushing/popping `options_stack`.
- Add `Writer::write_command_with_options(&mut self, command, options, param_options)` forwarding `ParamFormatSelector` overrides.
- Upgrade `Writer::command` and `OptionsProxy::command` `kwargs` to `&HashMap<String, CompositeValue>`.
- Add `Runtime::get_writer(&self, writer, config)` inheriting `parser_config.command_threshold`.

## Python (`koilang-py`) Design

1. **Fix `bool` vs `int` conversion bug** in `rust/src/command.rs::py_to_rs_value`: check `PyBool` / `bool` before `i64` so Python booleans map to `Value::Bool` instead of `Value::Int`.
2. **Add `Runtime.execute_str(text, *, name="<string>", position=None, label=None, find_label=None)`** wrapping `text` in a named `io.StringIO` stream.
3. **Align `@end` lifecycle order**: notify `@end` in reverse stack order (`reversed(list(self.env_stack))`) and iterate a snapshot (`list(self.env_stack)`) for both `@start` and `@end` to match `koilang-rs` and prevent mutation-during-iteration bugs.
