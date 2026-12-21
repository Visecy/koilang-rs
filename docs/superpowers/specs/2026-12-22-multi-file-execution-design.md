# Multi-File Execution & Jump Design (`koilang-rs` & `koilang-py`)

Date: 2026-12-22

## 1. Overview & Motivation

Currently, both `koilang-rs` and `koilang-py` tie parsing and control-flow state directly to a single flat execution cursor on `Runtime` (`parser`, `command_cache`, `label_index`, `current_position`):

- **`koilang-py`**: holds `self._parser: Optional[Parser]` on `Runtime` and rejects re-entrant `execute()` calls; jumps rely on raising `JumpRequest(KoiRuntimeError)` caught by the single `execute()` loop.
- **`koilang-rs`**: keeps `Parser<S>` as a generic stack-local variable inside `execute<S: TextInputSource>()`; control flow returns `DispatchResult` (`Continue`, `Jump(usize)`, `ProbeNeeded`, `Error`), while `#[command_handler]` currently hardcodes `DispatchResult::Continue`.

This single-file assumption blocks multi-file directives such as `#include "sub.koi"`, `#call "lib.koi" "fn"`, `#return`, and cross-file `#goto "ch2.koi" "scene_b"`.

### Goals

1. Support **nested call-and-return execution** (`#include` / `#call` / `#return`) and **non-returning cross-file switching / jumping** (`#goto file:label`) under a single unified architecture across Rust and Python.
2. Support **streaming mode (`cache_enabled == false`)** for `#include` and file switching from file start without requiring full command caching in memory.
3. Support **cached mode (`cache_enabled == true`)** with per-source unit caching and reuse across repeated includes and cross-file jumps, including lazy forward probing of labels in newly loaded files.
4. Support both **pluggable `SourceResolver`** (defaulting to relative local file paths, customizable for virtual filesystems / in-memory scripts) and **direct raw sources** (`Box<dyn TextInputSource>` / `IO[str]`).
5. Eliminate legacy single-file vs multi-file duplication (no backward-compatibility constraints for this pre-stable version).

### Non-Goals

- Built-in `#include` / `#goto` / `#return` language keywords (KoiLang remains host-defined; `Runtime` provides the execution primitives that handlers invoke).
- Scoped environment stacks per file (`env_stack` remains orthogonal to `call_stack`).
- Rust `kwargs` parsing and Rust middleware chain wiring (tracked separately).

---

## 2. Core Data Model

`Runtime` splits its single-file state into two orthogonal layers: **per-source unit storage** (`units`) and an **explicit call-frame stack** (`call_stack`).

```text
Runtime
├── env_stack          : shared command handler stack (orthogonal to call_stack)
├── middleware         : command middleware chain
├── parser_config      : default ParserConfig
├── resolver           : SourceResolver (default: FileSourceResolver)
├── label_extractor    : optional default Command -> Option<String> extractor
├── cache_enabled      : bool (default: false)
├── max_call_depth     : usize (default: 64)
├── next_anon_id       : u64 (monotonic counter for anonymous sources)
├── units              : Map<SourceId, ScriptUnit>
└── call_stack         : Vec<CallFrame>
```

### 2.1 `SourceId`

Uniquely identifies a loaded script unit:

- `Named(String)`: canonical key returned by `SourceResolver::resolve_id` (e.g., normalized file path or virtual module key `"chapters/ch1.koi"`).
- `Anonymous(u64)`: unique monotonic ID assigned to direct raw sources (`StringInputSource`, `io.StringIO`, custom streams) or transient non-cached loads.

### 2.2 `ScriptUnit`

Holds the parsing and cached command state for one source:

- `id: SourceId`: unique key in `Runtime.units` (`Named(...)` for persistent cached units, `Anonymous(u64)` for direct raw sources or transient streaming loads).
- `resolved_id: Option<SourceId>`: logical `Named(...)` ID when loaded via `SourceResolver` (preserved even in streaming mode so nested relative `#include`s resolve against the current file's path).
- `display_name: String`: human-readable name for diagnostics and stack traces (path or `source_name()`).
- `parser: Option<Parser<Box<dyn TextInputSource>>>` (Rust) / `Optional[Parser]` (Python): lazy streaming parser; set to `None` once EOF is reached to release OS file handles promptly.
- `commands: Vec<Command>`: populated only while `cache_enabled == true`.
- `labels: Map<String, usize>`: per-file label index (`label_name -> command index`).
- `eof_reached: bool`
- `persistent: bool`: whether this unit stays in `Runtime.units` after no frame references it (`true` for resolved `Named` units loaded while `cache_enabled == true`; `false` otherwise).

### 2.3 `CallFrame` & `CallFrameInfo`

Represents one active execution cursor on `call_stack`:

- `unit_id: SourceId`
- `next_pos: usize`: index of the next command to fetch/execute in `unit`.
- `current_pos: Option<usize>`: index of the command currently being dispatched (`None` before first fetch in the frame).

Public read-only snapshot `CallFrameInfo` exposes `{ source_id, display_name, position }` for diagnostics and error reporting.

Because `CallFrame` only holds a `unit_id` and cursors, **multiple frames may concurrently reference the same `ScriptUnit`** (e.g., recursive subroutine calls inside one cached file or nested re-entry of a cached module) without interfering with each other.

### 2.4 `SourceTarget` & `EntryPoint`

- **`SourceTarget`**:
  - `Current`: the top frame's current unit (enables same-file jumps and same-file subroutine `call` + `ret`).
  - `Path(String)`: logical path/identifier resolved via `SourceResolver`.
  - `Direct { source, name? }`: caller-provided input source bypassing `SourceResolver`.
- **`EntryPoint`**:
  - `Start` (default): position `0`; valid in both streaming and cached modes.
  - `Position(usize)`: command index `n`; requires `cache_enabled == true`.
  - `Label(String)` (plus optional per-call `find_label` override in Python): target label in the destination unit; requires `cache_enabled == true`.

### 2.5 `SourceResolver`

Two-step interface so cache hits never open files unnecessarily:

1. `resolve_id(target: str, current: Optional[SourceId]) -> SourceId`: resolves `target` relative to `current` (if any) and returns a normalized `SourceId::Named(...)`.
2. `open(source_id: &SourceId) -> Source`: opens the underlying input source only when `units` does not have a reusable unit (or in streaming mode).

Default implementation **`FileSourceResolver`**:
- When `current` is `SourceId::Named(cur_path)` and `target` is relative, resolves relative to `Path::parent(cur_path)`; otherwise resolves relative to the process working directory.
- Normalizes path components (lexical normalization / `canonicalize` fallback) to produce a deterministic `SourceId::Named`.

---

## 3. Caching & Unit Lifecycle

### 3.1 Streaming Mode (`cache_enabled == false`, default)

- `call(target, Start)` and `jump(target, Start)` work without enabling cache.
- Each load creates a fresh transient `ScriptUnit` with `persistent = false` and an `Anonymous(next_id)` unit key (while preserving the resolved path as `display_name` and optional `logical_id` on the unit for relative path resolution of nested `#include`s).
  - **Important detail**: even in streaming mode, `FileSourceResolver` needs the current file's path so `a/b.koi` can `#include "c.koi"` -> `a/c.koi`. Therefore `ScriptUnit` stores `resolved_id: Option<SourceId>` (the `Named(...)` ID when loaded through a resolver), while `units` keys transient non-cached units by a fresh `Anonymous(u64)` so two nested opens of the same file get independent `Parser` instances.
- When a frame pops (EOF, `ret()`, or replaced by `jump`), if `!unit.persistent` and no remaining frame on `call_stack` references `unit.id`, the unit is removed from `units` immediately, dropping its `Parser` and file handle. Memory is $O(\text{call\_depth})$.
- Requesting `EntryPoint::Position`, `EntryPoint::Label`, `register_label`, `scan_and_jump`, or `probe_until` returns `CacheRequired`.

### 3.2 Cached Mode (`cache_enabled == true`)

- Units loaded via `SourceResolver` are keyed by `SourceId::Named(...)` with `persistent = true` and remain in `units` after frames pop.
- Re-entering a cached unit reuses `commands` and `labels`; `parser` is only polled when `next_pos >= commands.len()` and `!eof_reached`.
- Direct raw sources (`SourceTarget::Direct`) use `Anonymous(u64)` with `persistent = false` (dropped when no frame references them, unless the user explicitly assigns a `SourceId` via a custom `SourceResolver`).

### 3.3 Dynamic Cache Switching & Invalidation

- **`enable_cache()`**: sets `cache_enabled = true`. Subsequent commands pulled from active frames' parsers append to their respective `unit.commands`.
- **`disable_cache()`**: sets `cache_enabled = false`; clears `commands` and `labels` on all active units; drops all units not currently referenced by `call_stack`; marks remaining active units `persistent = false` so they are freed on pop. Active frames' live `parser`s continue streaming uninterrupted.
- **`invalidate_source(id)`**: if `id` is not referenced on `call_stack`, removes it from `units`; if currently active, marks `persistent = false` (and re-keys or drops it on pop) so future loads re-open from disk.

---

## 4. Unified Control Flow & Trampoline Execution Loop

Single-file jumps and cross-file switches are unified into **three control-flow primitives** plus local scanning:

| Primitive | Effect on `call_stack` | Typical Directives |
|---|---|---|
| `call(target, entry)` | Pushes a new `CallFrame` onto `call_stack` (caller resumes at `exec_pos + 1` upon EOF or `ret()`) | `#include "a.koi"`, `#call "lib.koi" "sub"`, same-file `#call "sub"` |
| `jump(target, entry)` | Replaces/updates the top `CallFrame` in place (stack depth unchanged) | `#goto label`, `#goto "ch2.koi" "scene_b"`, `#switch "ch2.koi"` |
| `ret()` | Pops the top `CallFrame`; returns to caller or terminates if stack is empty | `#return` |
| `probe(strategy, offset, jump)` | Scans forward in top frame's unit (`jump=true` for `scan_and_jump`/`jump_to_matching`, `jump=false` for `probe_until`) | `#if`/`#else`/`#endif`, forward scan |

### 4.1 Atomic Transition Rule

For both `call` and `jump`:
1. Validate preconditions (`max_call_depth` for `call`; `cache_enabled` for non-`Start` entries).
2. Resolve and load (or hit cache for) the target `ScriptUnit`.
3. Resolve `entry` into a validated concrete `target_pos`:
   - `Start`: `0` (always valid; if the target file is empty, the first fetch hits EOF and cleanly pops the frame).
   - `Position(pos)`: fill target unit's cache up to `pos`; if `pos >= unit.commands.len()`, return `PositionOutOfBounds`.
   - `Label(name)`: look up `unit.labels[name]`. If absent and a label extractor is available (per-call override or `Runtime.label_extractor`), lazily pull from `unit.parser` into `unit.commands`, registering every discovered label in `unit.labels`, until `name` is found or EOF (returning `LabelNotFound`).
4. **Only after steps 1–3 succeed** mutate `call_stack` (push for `call`, replace top frame + cleanup unreferenced old unit for `jump`). If any step fails, any newly created non-persistent unit is cleaned up via `cleanup_unit_if_unused` and `call_stack` remains untouched at the failing call site.

### 4.2 Trampoline Loop State Machine

```text
loop:
  1. Peek top_frame = call_stack.last(); if None -> break (Ok).
  2. Fetch command for top_frame from units[top_frame.unit_id]:
     - If cache_enabled && top_frame.next_pos < unit.commands.len():
         exec_pos = top_frame.next_pos
         cmd = unit.commands[exec_pos].clone()
     - Else:
         match unit.parser.next_command():
           Some(cmd):
             if cache_enabled:
               unit.commands.push(cmd.clone())
               exec_pos = unit.commands.len() - 1
             else:
               exec_pos = top_frame.next_pos
           None (EOF):
             unit.eof_reached = true
             unit.parser = None
             pop top_frame & cleanup_unit_if_unused(top_frame.unit_id)
             continue
           Err(parse_err):
             return Err(parse_err with call_stack snapshot)
  3. Advance cursor BEFORE dispatch:
       top_frame.current_pos = Some(exec_pos)
       top_frame.next_pos = exec_pos + 1
  4. Dispatch cmd (middleware -> env_stack):
     - Continue:
         (nothing to do; next_pos already points to exec_pos + 1)
     - Jump { target, entry }:
         resolve target unit & target_pos atomically
         if target is Current:
           top_frame.next_pos = target_pos
         else:
           pop old_frame & cleanup_unit_if_unused(old_frame.unit_id)
           push CallFrame { unit_id: target_unit_id, next_pos: target_pos, current_pos: None }
     - Call { target, entry }:
         check call_stack.len() < max_call_depth
         resolve target unit & target_pos atomically
         push CallFrame { unit_id: target_unit_id, next_pos: target_pos, current_pos: None }
     - Return:
         pop old_frame & cleanup_unit_if_unused(old_frame.unit_id)
     - Probe { strategy, offset, jump }:
         scan unit.commands from exec_pos + 1 onward, pulling from unit.parser as needed
         if matched at pos:
           if jump:
             validate target = pos + offset in bounds (fill cache if offset > 0)
             top_frame.next_pos = target
           (if !jump: keep top_frame.next_pos unchanged — fixes Rust probe_until bug)
         else (EOF):
           if jump: return Err(JumpTargetNotFound)
     - Error(e):
         return Err(e with call_stack snapshot)
```

---

## 5. Rust (`koilang-rs`) Specification

### 5.1 Module Structure

- `src/source.rs` *(new)*: `SourceId`, `SourceTarget`, `EntryPoint`, `SourceResolver`, `FileSourceResolver`, `ScriptUnit`, `CallFrame`, `CallFrameInfo`.
- `src/error.rs`: expand `KoiError` with multi-file variants & call-stack context; update `DispatchResult<E = KoiError>` to the unified enum (`Continue`, `Jump`, `Call`, `Return`, `Probe`, `Error`).
- `src/runtime.rs`: replace flat single-file fields with `units`, `call_stack`, `resolver`, `label_extractor`, `max_call_depth`; implement trampoline loop, atomic transitions, and unified control-flow helper methods.
- `koilang-macros/src/lib.rs`: update `#[command_handler]` to inspect method return types.

### 5.2 Key Types & Signatures

```rust
pub enum SourceId {
    Named(String),
    Anonymous(u64),
}

pub enum SourceTarget {
    Current,
    Path(String),
    Direct {
        source: Box<dyn TextInputSource>,
        name: Option<String>,
    },
}

// Convenient conversions: &str, String, &Path, PathBuf -> SourceTarget::Path(...)
impl SourceTarget {
    pub fn direct<S: TextInputSource + 'static>(source: S) -> Self { ... }
    pub fn direct_named<S: TextInputSource + 'static>(source: S, name: impl Into<String>) -> Self { ... }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EntryPoint {
    #[default]
    Start,
    Position(usize),
    Label(String),
}

pub enum DispatchResult<E = KoiError> {
    Continue,
    Jump { target: SourceTarget, entry: EntryPoint },
    Call { target: SourceTarget, entry: EntryPoint },
    Return,
    Probe {
        strategy: Box<dyn FnMut(&Command, usize) -> bool>,
        offset: i32,
        jump: bool,
    },
    Error(E),
}

pub trait SourceResolver: Send + 'static {
    fn resolve_id(&self, target: &str, current: Option<&SourceId>) -> Result<SourceId>;
    fn open(&self, id: &SourceId) -> Result<Box<dyn TextInputSource>>;
}
```

### 5.3 `Runtime` Public API (Rust)

- **Configuration**:
  - `Runtime::new()` / `Runtime::with_config(ParserConfig)`
  - `set_resolver(&mut self, resolver: Box<dyn SourceResolver>)`
  - `set_label_extractor<F>(&mut self, extractor: F) where F: Fn(&Command) -> Option<String> + Send + 'static`
  - `set_max_call_depth(&mut self, depth: usize)`
  - `enable_cache(&mut self)` / `disable_cache(&mut self)` / `is_cache_enabled(&self) -> bool`
  - `invalidate_source(&mut self, id: &SourceId)`
- **Execution Entrypoints**:
  - `execute_file<P: AsRef<Path>>(&mut self, path: P) -> Result<()>` (resolves via `SourceResolver` so relative `#include` works automatically)
  - `execute_str(&mut self, source: &str) -> Result<()>` (direct `StringInputSource`)
  - `execute_source<S: TextInputSource + 'static>(&mut self, source: S) -> Result<()>` (direct `Box<dyn TextInputSource>`)
  - `execute_target(&mut self, target: SourceTarget, entry: EntryPoint) -> Result<()>`
- **Control Flow Helpers (return `DispatchResult`)**:
  - `call(&self, target: impl Into<SourceTarget>) -> DispatchResult` (`EntryPoint::Start`)
  - `call_at(&self, target: impl Into<SourceTarget>, entry: EntryPoint) -> DispatchResult`
  - `jump(&self, target: impl Into<SourceTarget>, entry: EntryPoint) -> DispatchResult`
  - `jump_to_position(&self, position: usize) -> DispatchResult`
  - `jump_to_label(&self, label: &str) -> DispatchResult`
  - `ret(&self) -> DispatchResult`
  - `scan_and_jump<F>(&self, strategy: F, offset: i32) -> DispatchResult`
  - `probe_until<F>(&self, strategy: F) -> DispatchResult`
  - `jump_to_matching(&self, start: &str, end: &str, alternative: Option<&str>, offset: i32) -> DispatchResult`
- **Inspection & Label Registration**:
  - `register_label(&mut self, label: &str, position: Option<usize>) -> Result<()>`
  - `current_source(&self) -> Option<&SourceId>` (returns logical `resolved_id` if present, else `unit.id`)
  - `current_position(&self) -> Option<usize>`
  - `call_stack(&self) -> Vec<CallFrameInfo>`

### 5.4 `#[command_handler]` Macro Return-Type Handling

In `koilang-macros/src/lib.rs`, inspect `method.sig.output`:
- `ReturnType::Default` (returns `()`): generate `self.#ident(...); #koi::DispatchResult::Continue`.
- Return type path ends with `DispatchResult`: generate `self.#ident(...)` directly.
- Return type path ends with `Result`: generate `match self.#ident(...) { Ok(()) => #koi::DispatchResult::Continue, Err(e) => #koi::DispatchResult::Error(e.into()) }`.

### 5.5 Note on `koicore` Compatibility

`koicore::parser::input` already implements `impl<T: TextInputSource + ?Sized> TextInputSource for Box<T>`, so `Parser<Box<dyn TextInputSource>>` requires **zero changes to `koicore`**.

---

## 6. Python (`koilang-py`) Specification

### 6.1 Module Structure

- `src/koilang/runtime/source.py` *(new)*: `SourceId`, `CallFrameInfo`, `SourceResolver` (`Protocol`), `FileSourceResolver`, internal `ScriptUnit` & `CallFrame`.
- `src/koilang/runtime/exception.py`:
  - `KoiRuntimeError` (carries optional `runtime` and `call_stack: list[CallFrameInfo]`)
  - `KoiRuntimeCommandNotFoundError`, `KoiSourceError`, `KoiMaxCallDepthError`, `KoiLabelNotFoundError`, `KoiCacheRequiredError`, `KoiPositionError`
  - `_ControlFlowSignal(BaseException)` *(does NOT inherit from `Exception` so handler `except Exception:` blocks cannot swallow it)*:
    - `JumpSignal(target, entry, runtime, find_label)`
    - `CallSignal(target, entry, runtime, find_label)`
    - `ReturnSignal(runtime)`
- `src/koilang/runtime/runtime.py`: trampoline loop, `units`, `call_stack`, `resolver`, `label_extractor`, `max_call_depth`.
- `src/koilang/runtime/context.py` & `__init__.py`: export context-bound functions mirroring `Runtime`.

### 6.2 `Runtime` & Context API (Python)

```python
class Runtime:
    def __init__(
        self,
        middleware: Optional[List[Middleware]] = None,
        config: Optional[ParserConfig] = None,
        *,
        resolver: Optional[SourceResolver] = None,
        label_extractor: Optional[Callable[[Command], Optional[str]]] = None,
        max_call_depth: int = 64,
        cache_enabled: bool = False,
    ) -> None: ...
```

- **Execution**:
  - `execute(source: Union[StrPathLike, IO[str]], *, position: Optional[int] = None, label: Optional[str] = None, find_label: Optional[LabelFinder] = None) -> None`
  - Passing `str` / `os.PathLike` goes through `self.resolver` (default `FileSourceResolver`); passing an `IO[str]` wraps as a direct `Anonymous` source.
  - Calling `execute()` while a trampoline loop is already active raises `KoiRuntimeError` (directing handlers to use `call()` / `jump()`).
- **Control Flow (both on `Runtime` and as context functions in `koilang.runtime`)**:
  - `call(target: Union[StrPathLike, IO[str], None] = None, *, position: Optional[int] = None, label: Optional[str] = None, find_label: Optional[LabelFinder] = None) -> NoReturn`
  - `jump(target: Union[StrPathLike, IO[str], None] = None, *, position: Optional[int] = None, label: Optional[str] = None, find_label: Optional[LabelFinder] = None) -> NoReturn`
  - `ret() -> NoReturn`
  - Convenience wrappers: `jump_to_position(pos)`, `jump_to_label(label, find_label=None)`, `scan_and_jump(strategy, offset=0)`, `probe_until(strategy)`, `jump_to_matching(start, end, alternative=None, offset=0)`, `register_label(label, position=None)`
- **Inspection & Cache**:
  - `current_source() -> Optional[SourceId]`
  - `current_position() -> Optional[int]` (and `get_current_position() -> int` raising `KoiCacheRequiredError` when cache disabled)
  - `call_stack() -> List[CallFrameInfo]`
  - `enable_cache()` / `disable_cache()` / `is_cache_enabled()` / `invalidate_source(source_id)`

Validation rule for `call` / `jump` kwargs: specifying both `position` and `label` simultaneously raises `ValueError`. If `target is None`, it targets the current unit (`Current`).

---

## 7. Orthogonality, Lifecycle & Error Handling

1. **Environment Stack (`env_stack`)**: completely orthogonal to `call_stack`. Included/switched files execute against the active `env_stack` and may freely call `env_enter` / `env_exit`.
2. **Lifecycle Hooks (`@start` / `@end`)**: driven by `lifecycle_depth` / `run_session()` at the outermost `execute()` boundary — fired once on session start and once when the entire `call_stack` drains or unwinds on error, never re-fired on `#include` or `jump`.
3. **Cycle & Recursion Guard**: `call` checks `call_stack.len() >= max_call_depth` before mutating state and fails with `MaxCallDepthExceeded` containing the full call stack snapshot.
4. **Error Diagnostics**:
   - Rust: `KoiError` wraps or attaches `Vec<CallFrameInfo>` (e.g., `KoiError::WithTrace { source: Box<KoiError>, stack: Vec<CallFrameInfo> }` or structured variants with `stack`), displaying the include chain clearly.
   - Python: `KoiRuntimeError` (and parse errors re-raised from the loop) carry `call_stack: list[CallFrameInfo]` (formatted in `__str__` or attached as an attribute without breaking `KoiParseError` subclasses).
5. **Cross-Runtime Guard (Python)**: `_ControlFlowSignal` stores `runtime`; catching a signal belonging to a different `Runtime` raises `KoiRuntimeError`.

---

## 8. Testing Strategy

Both `koilang-rs` (`cargo test`) and `koilang-py` (`pytest`) will implement a mirrored test suite covering:

1. **Streaming Multi-File Execution (`cache_enabled = false`)**:
   - Nested `#include` chain (`a.koi -> b.koi -> c.koi -> back to b -> back to a`).
   - Relative path resolution across nested subdirectories (`dir1/a.koi` includes `dir2/b.koi`, which includes `c.koi` in `dir1/dir2/`).
   - Early return via `ret()` skips remaining commands in child file and resumes caller.
   - Non-returning file switch via `jump(target, Start)` replaces top frame without increasing `call_stack` depth (verify switching > `max_call_depth` times succeeds without stack overflow).
2. **Cached Mode & Cross-File Entry Points (`cache_enabled = true`)**:
   - Repeated `#include` of the same file hits `units` cache (`open()` called only once, verified with a counting mock `SourceResolver`).
   - Cross-file `jump("b.koi", Label("target"))` on a never-executed file lazily probes `b.koi` using `label_extractor` and jumps directly to `target`.
   - Ping-pong jumps between `a.koi` and `b.koi` reuse cached commands and labels.
   - Same-file subroutine `call(Current, Label("sub"))` + `ret()`, including bounded recursion (verifying two frames safely share one `ScriptUnit`).
   - `invalidate_source` forces re-open on next load.
3. **Custom `SourceResolver` & Direct Sources**:
   - In-memory map resolver (`HashMap<String, String>` / `dict[str, str]`).
   - Calling a direct raw source (`StringInputSource` / `io.StringIO`) from inside a file-backed script.
4. **Error Handling & Atomicity**:
   - Circular `#include` (`a -> b -> a`) hits `max_call_depth` with accurate call stack.
   - Missing file / missing cross-file label / out-of-bounds position fails atomically without corrupting `call_stack` or caller cursor.
   - `EntryPoint::Position` / `EntryPoint::Label` in streaming mode fails with `CacheRequired`.
   - Python handler `except Exception:` does not swallow `call()` / `jump()` / `ret()` signals.
5. **Lifecycle, Dynamic Cache & Rust Macros**:
   - `@start` / `@end` fire exactly once across multi-file `call` and `jump`.
   - `env_stack` mutations inside an included file persist after returning to caller.
   - Dynamic `enable_cache()` and `disable_cache()` mid-execution across files work cleanly.
   - Rust `#[command_handler]` methods returning `()`, `DispatchResult`, and `Result<()>` all dispatch properly, including `probe_until` not erroneously jumping.
