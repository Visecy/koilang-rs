# Phase B Design: Stepping, Suspend/Resume, Snapshot/Restore, and Native Async (`koilang-rs`)

## Goals

1. **Explicit stepping & suspension (`start` / `step` / `Yield` / `resume` / `abort`)**:
   - Allow external event loops (games, dialogue engines, interactive CLIs) to drive KoiLang scripts one command at a time or run until a handler yields control with a typed payload (`YieldValue`).
   - Support passing an optional resume value back into the runtime (`resume_with` / `take_resume_value`).
2. **Lightweight execution snapshots (`snapshot` / `snapshot_at_current` / `restore`)**:
   - Export active `call_stack` frames as `ExecutionSnapshot { frames: Vec<FrameSnapshot> }` (with optional `serde` feature support).
   - Restore execution from any named-source snapshot via `SourceResolver`.
3. **Runtime-agnostic native `async` support (`AsyncCommandHandler`, `AsyncMiddlewareFn`, `#[command_handler]`)**:
   - Zero async-runtime dependencies (`std::future::Future` + `Pin<Box<dyn Future + Send + '_>>`).
   - Make `Runtime: Send` (by adding `+ Send` to `TextInputSource` trait objects, `ProbeStrategy`, and `YieldValue`), so `execute_async()` / `step_async()` futures are `Send` and compatible with `tokio::spawn`.
   - Allow sync `CommandHandler` and async `AsyncCommandHandler` to coexist in the same `Runtime` and mix sync/async `#[command]` methods inside a single `#[command_handler]` `impl` block.

## Core Types

- `YieldValue`: wraps `Box<dyn Any + Send>` with `new<T>()`, `empty()`, `downcast<T>()`, `downcast_ref<T>()`.
- `StepOutcome`: `Stepped | Yielded(YieldValue) | Finished`.
- `DispatchResult::Yield(YieldValue)`: suspends the active step after recording the current frame position (`next_pos = exec_pos + 1`).
- `FrameSnapshot { source_id: String, next_pos: usize }` & `ExecutionSnapshot { frames: Vec<FrameSnapshot> }`.
- `BoxFuture<'a, T>`: `Pin<Box<dyn Future<Output = T> + Send + 'a>>`.
- `AsyncCommandHandler`:
  - `handle_command_async<'a>(&'a mut self, name: &'a str, args: &'a [Value], kwargs: &'a HashMap<String, CompositeValue>, runtime: &'a mut Runtime) -> BoxFuture<'a, DispatchResult>`
  - `can_handle(&self, _name: &str) -> bool { true }` (macro generates exact command match when no fallback).
- `AsyncMiddlewareFn` & `AsyncNext<'a>`: onion-model middleware chain for async dispatch.

## Execution State Machine

- `Runtime` tracks `session_owned: bool` (whether `start*`/`restore*` opened a lifecycle session that must emit `@end` on finish, error, or `abort()`), `suspended: bool`, and `resume_value: Option<YieldValue>`.
- Sync and async drivers share pure state-transition helpers:
  - `fetch_next_ast(&mut self) -> Result<FetchStep>`
  - `apply_dispatch_result(&mut self, res: DispatchResult, ast: &AstCommand, exec_pos: usize) -> Result<StepOutcome>`
  - `finish_session_if_done()` / `abort()` / `abort_async()`
- Sync `execute*` wraps `start*` + stepping loop; encountering `Yield` in blocking `execute*` aborts cleanly and returns a `KoiError::Runtime` instructing the caller to use stepping APIs.
- Sync `step()` encountering an `AsyncCommandHandler` (where `can_handle(name)` is true) or an `AsyncMiddlewareFn` returns a clear `KoiError::Runtime` instructing the caller to use `step_async()` / `execute_async()`.

## Macro Support (`koilang-macros`)

- `#[command_handler]` inspects all `#[command]` methods in the `impl` block:
  - If any `#[command]` method is `async fn`, or the attribute is `#[command_handler(async)]`, it emits `impl AsyncCommandHandler for T` (mixing `fn` and `async fn` commands freely inside a single `Box::pin(async move { ... })` body, plus an exact `can_handle` override when no fallback is present).
  - Otherwise it emits `impl CommandHandler for T` (100% backwards-compatible).
