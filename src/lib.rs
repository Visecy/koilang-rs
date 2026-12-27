//! KoiLang Rust Wrapper
//!
//! This crate provides a high-level Rust wrapper around the `koicore` library
//! for executing and generating KoiLang scripts. It provides equivalent functionality
//! to the Python `koilang_py` package with Rust's type safety and performance.
//!
//! # Features
//!
//! - **Runtime**: Execute KoiLang scripts across single or multiple files with environment stack management
//! - **CommandHandler**: Trait-based command handling with static dispatch and full `CompositeValue` kwargs
//! - **Macros**: Procedural macros for automatic `CommandHandler` implementation
//! - **Middleware**: Onion-style middleware chain for command interception and transformation
//! - **Caching**: Per-source command caching for jumps, labels, and cross-file navigation
//! - **Writer**: Programmatic KoiLang generation with indentation and scoped formatting options
//!
//! # Examples
//!
//! ## Using Macros for Command Registration
//!
//! ```rust,ignore
//! use koilang::{Runtime, command, command_handler};
//!
//! struct MyEnv {
//!     counter: i32,
//! }
//!
//! #[command_handler]
//! impl MyEnv {
//!     #[command]
//!     fn greet(&mut self, name: String) {
//!         println!("Hello, {}!", name);
//!     }
//!
//!     #[command(name = "@start")]
//!     fn on_start(&mut self) {
//!         println!("Environment started");
//!     }
//!
//!     #[command(name = "@end")]
//!     fn on_end(&mut self) {
//!         println!("Environment ended");
//!     }
//! }
//!
//! let mut runtime = Runtime::new();
//! runtime.env_enter(Box::new(MyEnv { counter: 0 }));
//! runtime.execute_str(r#"#greet "Alice""#).unwrap();
//! ```
//!
//! ## Manual CommandHandler Implementation
//!
//! ```rust
//! use koilang::{CommandHandler, CompositeValue, DispatchResult, KoiError, Runtime, Value};
//! use std::collections::HashMap;
//!
//! struct MyEnv;
//!
//! impl CommandHandler for MyEnv {
//!     fn handle_command(
//!         &mut self,
//!         name: &str,
//!         args: &[Value],
//!         _kwargs: &HashMap<String, CompositeValue>,
//!         _runtime: &mut Runtime,
//!     ) -> DispatchResult {
//!         match name {
//!             "greet" => {
//!                 let name = args
//!                     .first()
//!                     .map(|v| match v {
//!                         Value::String(s) => s.as_str(),
//!                         _ => "World",
//!                     })
//!                     .unwrap_or("World");
//!                 println!("Hello, {}!", name);
//!                 DispatchResult::Continue
//!             }
//!             _ => DispatchResult::Error(KoiError::command_not_found(name)),
//!         }
//!     }
//! }
//!
//! let mut runtime = Runtime::new();
//! runtime.env_enter(Box::new(MyEnv));
//! runtime.execute_str(r#"#greet "Alice""#).unwrap();
//! ```
//!
//! ## Programmatic Generation
//!
//! ```rust
//! use koilang::Writer;
//! use std::collections::HashMap;
//!
//! let mut buffer = Vec::new();
//! let mut writer = Writer::new(&mut buffer, None).unwrap();
//!
//! writer.command("character", &["Alice".into(), "Hello!".into()], &HashMap::new()).unwrap();
//! writer.text("This is narrative text.").unwrap();
//! drop(writer);
//!
//! println!("{}", String::from_utf8(buffer).unwrap());
//! ```

// Module declarations
mod error;
mod extract;
mod handler;
mod runtime;
mod source;
mod writer;

/// Internal macro support module (not part of the stable public API).
#[doc(hidden)]
pub mod __private {
    pub use crate::extract::*;
}

// Public exports
pub use error::{
    ArgTarget, DispatchResult, KoiError, ProbeStrategy, Result, StepOutcome, YieldValue,
};
pub use handler::{AsyncCommandHandler, BoxFuture, CommandHandler};
pub use runtime::{AsyncMiddlewareFn, AsyncNext, CommandBuilder, MiddlewareFn, Next, Runtime};
pub use source::{
    CallFrameInfo, EntryPoint, ExecutionSnapshot, FileSourceResolver, FrameSnapshot, SourceId,
    SourceResolver, SourceTarget,
};
pub use writer::{OptionsProxy, Writer};

// Re-export macros
pub use koilang_macros::{command, command_handler};

// Re-export koicore / koiast types for convenience
pub use koicore::koiast;
pub use koicore::parser::{ParseError, ParseErrorKind, Parser, ParserConfig, TextInputSource};
pub use koicore::writer::{FormatterOptions, ParamFormatSelector, WriterConfig};
pub use koicore::{
    AstCommand, Command, CompositeValue, Diagnostic, DiagnosticLabel, LineCol, LineIndex,
    Parameter, SourceLocation, Span, Spanned, SpannedCompositeValue, SpannedParameter, Value,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    type SharedLog = Arc<Mutex<Vec<String>>>;

    struct TestEnv {
        commands: Vec<String>,
    }

    impl CommandHandler for TestEnv {
        fn handle_command(
            &mut self,
            name: &str,
            _args: &[Value],
            _kwargs: &HashMap<String, CompositeValue>,
            _runtime: &mut Runtime,
        ) -> DispatchResult {
            self.commands.push(name.to_string());
            DispatchResult::Continue
        }
    }

    #[test]
    fn test_integration() {
        let mut runtime = Runtime::new();
        let env = Box::new(TestEnv { commands: vec![] });
        runtime.env_enter(env);

        runtime.execute_str(r#"#test_command"#).unwrap();
        let _ = runtime.execute_command("another_command", &[], &HashMap::new());
    }

    struct MacroTestEnv {
        commands: SharedLog,
        last_name: Arc<Mutex<String>>,
    }

    impl MacroTestEnv {
        fn new() -> (Self, SharedLog, Arc<Mutex<String>>) {
            let commands = Arc::new(Mutex::new(Vec::new()));
            let last_name = Arc::new(Mutex::new(String::new()));
            (
                Self {
                    commands: commands.clone(),
                    last_name: last_name.clone(),
                },
                commands,
                last_name,
            )
        }
    }

    #[command_handler]
    impl MacroTestEnv {
        #[command]
        fn greet(&mut self, name: String) {
            self.commands
                .lock()
                .unwrap()
                .push(format!("greet: {}", name));
            *self.last_name.lock().unwrap() = name;
        }

        #[command(name = "say_hello")]
        fn hello(&mut self) {
            self.commands.lock().unwrap().push("hello".to_string());
        }

        #[command(name = "@start")]
        fn on_start(&mut self) {
            self.commands.lock().unwrap().push("@start".to_string());
        }

        #[command(name = "@end")]
        fn on_end(&mut self) {
            self.commands.lock().unwrap().push("@end".to_string());
        }

        #[command(name = "@text")]
        fn on_text(&mut self, content: String) {
            self.commands
                .lock()
                .unwrap()
                .push(format!("text: {}", content));
        }

        #[command(name = "@annotation")]
        fn on_annotation(&mut self, ann: String) {
            self.commands
                .lock()
                .unwrap()
                .push(format!("annotation: {}", ann));
        }
    }

    #[test]
    fn test_macro_basic_command() {
        let mut runtime = Runtime::new();
        let (env, commands, last_name) = MacroTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("greet", &["Alice".into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "greet: Alice");
        assert_eq!(*last_name.lock().unwrap(), "Alice");
    }

    #[test]
    fn test_macro_custom_name() {
        let mut runtime = Runtime::new();
        let (env, commands, _) = MacroTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("say_hello", &[], &HashMap::new()),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "hello");
    }

    #[test]
    fn test_macro_lifecycle_hooks() {
        let mut runtime = Runtime::new();
        let (env, commands, _) = MacroTestEnv::new();
        runtime.env_enter(Box::new(env));

        runtime.execute_str(r#"#greet "Test""#).unwrap();

        let cmds = commands.lock().unwrap();
        assert!(cmds.contains(&"@start".to_string()));
        assert!(cmds.contains(&"@end".to_string()));
    }

    #[test]
    fn test_macro_text_command() {
        let mut runtime = Runtime::new();
        let (env, commands, _) = MacroTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("@text", &["Hello World".into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "text: Hello World");
    }

    #[test]
    fn test_macro_annotation_command() {
        let mut runtime = Runtime::new();
        let (env, commands, _) = MacroTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("@annotation", &["note".into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "annotation: note");
    }

    struct RuntimeInjectionTestEnv {
        commands: SharedLog,
        runtime_accessed: Arc<Mutex<bool>>,
    }

    impl RuntimeInjectionTestEnv {
        fn new() -> (Self, SharedLog, Arc<Mutex<bool>>) {
            let commands = Arc::new(Mutex::new(Vec::new()));
            let runtime_accessed = Arc::new(Mutex::new(false));
            (
                Self {
                    commands: commands.clone(),
                    runtime_accessed: runtime_accessed.clone(),
                },
                commands,
                runtime_accessed,
            )
        }
    }

    #[command_handler]
    impl RuntimeInjectionTestEnv {
        #[command(name = "with_runtime")]
        fn with_runtime(&mut self, runtime: &mut Runtime) {
            let _ = runtime.is_cache_enabled();
            *self.runtime_accessed.lock().unwrap() = true;
            self.commands
                .lock()
                .unwrap()
                .push("with_runtime".to_string());
        }

        #[command(name = "runtime_and_args")]
        fn runtime_and_args(&mut self, runtime: &mut Runtime, name: String, count: i32) {
            let _ = runtime.is_cache_enabled();
            *self.runtime_accessed.lock().unwrap() = true;
            self.commands
                .lock()
                .unwrap()
                .push(format!("runtime_and_args: {} {}", name, count));
        }

        #[command(name = "without_runtime")]
        fn without_runtime(&mut self, name: String) {
            self.commands
                .lock()
                .unwrap()
                .push(format!("without_runtime: {}", name));
        }

        #[command(name = "runtime_first")]
        fn runtime_first(&mut self, runtime: &mut Runtime, arg1: String) {
            let _ = runtime.is_cache_enabled();
            *self.runtime_accessed.lock().unwrap() = true;
            self.commands
                .lock()
                .unwrap()
                .push(format!("runtime_first: {}", arg1));
        }
    }

    #[test]
    fn test_runtime_injection_only_runtime() {
        let mut runtime = Runtime::new();
        let (env, commands, accessed) = RuntimeInjectionTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("with_runtime", &[], &HashMap::new()),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "with_runtime");
        assert!(*accessed.lock().unwrap());
    }

    #[test]
    fn test_runtime_injection_with_args() {
        let mut runtime = Runtime::new();
        let (env, commands, accessed) = RuntimeInjectionTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command(
                "runtime_and_args",
                &["Alice".into(), 42i64.into()],
                &HashMap::new()
            ),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "runtime_and_args: Alice 42");
        assert!(*accessed.lock().unwrap());
    }

    #[test]
    fn test_runtime_injection_backward_compat() {
        let mut runtime = Runtime::new();
        let (env, commands, _) = RuntimeInjectionTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("without_runtime", &["Bob".into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "without_runtime: Bob");
    }

    #[test]
    fn test_runtime_injection_first_position() {
        let mut runtime = Runtime::new();
        let (env, commands, accessed) = RuntimeInjectionTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("runtime_first", &["Test".into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let cmds = commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], "runtime_first: Test");
        assert!(*accessed.lock().unwrap());
    }

    struct StrictTypeTestEnv;

    #[command_handler]
    impl StrictTypeTestEnv {
        #[command]
        fn take_int(&mut self, _value: i64) {}

        #[command]
        fn take_float(&mut self, _value: f64) {}

        #[command]
        fn take_bool(&mut self, _value: bool) {}

        #[command]
        fn take_string(&mut self, _value: String) {}
    }

    #[test]
    fn test_strict_type_checks() {
        let mut runtime = Runtime::new();
        runtime.env_enter(Box::new(StrictTypeTestEnv));

        assert!(matches!(
            runtime.execute_command("take_int", &[42i64.into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let result = runtime.execute_command("take_int", &[2.5f64.into()], &HashMap::new());
        assert!(
            matches!(result, DispatchResult::Error(ref e) if e.to_string().contains("expected Int, got Float"))
        );

        let result = runtime.execute_command("take_int", &["hello".into()], &HashMap::new());
        assert!(
            matches!(result, DispatchResult::Error(ref e) if e.to_string().contains("expected Int, got String"))
        );

        assert!(matches!(
            runtime.execute_command("take_float", &[2.5f64.into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let result = runtime.execute_command("take_float", &[42i64.into()], &HashMap::new());
        assert!(
            matches!(result, DispatchResult::Error(ref e) if e.to_string().contains("expected Float, got Int"))
        );

        let result = runtime.execute_command("take_float", &["hello".into()], &HashMap::new());
        assert!(
            matches!(result, DispatchResult::Error(ref e) if e.to_string().contains("expected Float, got String"))
        );

        assert!(matches!(
            runtime.execute_command("take_bool", &[true.into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let result = runtime.execute_command("take_bool", &[1i64.into()], &HashMap::new());
        assert!(
            matches!(result, DispatchResult::Error(ref e) if e.to_string().contains("expected Bool, got Int"))
        );

        assert!(matches!(
            runtime.execute_command("take_string", &["hello".into()], &HashMap::new()),
            DispatchResult::Continue
        ));

        let result = runtime.execute_command("take_string", &[42i64.into()], &HashMap::new());
        assert!(
            matches!(result, DispatchResult::Error(ref e) if e.to_string().contains("expected String, got Int"))
        );
    }

    struct AllowIntToFloatTestEnv {
        received_value: Arc<Mutex<Option<f64>>>,
    }

    impl AllowIntToFloatTestEnv {
        fn new() -> (Self, Arc<Mutex<Option<f64>>>) {
            let received_value = Arc::new(Mutex::new(None));
            (
                Self {
                    received_value: received_value.clone(),
                },
                received_value,
            )
        }
    }

    #[command_handler]
    impl AllowIntToFloatTestEnv {
        #[command(name = "take_float_with_int", allow_int_to_float)]
        fn take_float_fn(&mut self, value: f64) {
            *self.received_value.lock().unwrap() = Some(value);
        }
    }

    #[test]
    fn test_allow_int_to_float_combined_attrs() {
        let mut runtime = Runtime::new();
        let (env, received) = AllowIntToFloatTestEnv::new();
        runtime.env_enter(Box::new(env));

        assert!(matches!(
            runtime.execute_command("take_float_with_int", &[42i64.into()], &HashMap::new()),
            DispatchResult::Continue
        ));
        assert_eq!(*received.lock().unwrap(), Some(42.0));

        assert!(matches!(
            runtime.execute_command("take_float_with_int", &[2.5f64.into()], &HashMap::new()),
            DispatchResult::Continue
        ));
        assert_eq!(*received.lock().unwrap(), Some(2.5));

        let result =
            runtime.execute_command("take_float_with_int", &["hello".into()], &HashMap::new());
        assert!(
            matches!(result, DispatchResult::Error(ref e) if e.to_string().contains("expected Float, got String"))
        );
    }

    struct AdvancedMacroEnv {
        log: SharedLog,
    }

    impl AdvancedMacroEnv {
        fn new() -> (Self, SharedLog) {
            let log = Arc::new(Mutex::new(Vec::new()));
            (Self { log: log.clone() }, log)
        }
    }

    #[command_handler]
    impl AdvancedMacroEnv {
        #[command(name = "move")]
        fn move_actor(
            &mut self,
            x: i64,
            y: Option<i64>,
            #[kwarg] speed: Option<f64>,
            #[kwarg(name = "tag")] alias_tag: Option<String>,
        ) {
            self.log.lock().unwrap().push(format!(
                "move:x={x},y={:?},speed={:?},tag={:?}",
                y, speed, alias_tag
            ));
        }

        #[command]
        fn configure(
            &mut self,
            name: &str,
            items: Vec<String>,
            opts: HashMap<String, i64>,
            raw: Option<CompositeValue>,
        ) {
            let mut opt_pairs: Vec<(String, i64)> = opts.into_iter().collect();
            opt_pairs.sort_by(|a, b| a.0.cmp(&b.0));
            self.log.lock().unwrap().push(format!(
                "configure:{name}:{items:?}:{opt_pairs:?}:{}",
                raw.is_some()
            ));
        }

        #[command]
        fn choices(&mut self, prompt: String, #[rest] options: Vec<String>) {
            self.log
                .lock()
                .unwrap()
                .push(format!("choices:{prompt}:{options:?}"));
        }

        #[command]
        fn inspect(&mut self, cmd: &Command, #[rest] rest: &[Value]) {
            self.log
                .lock()
                .unwrap()
                .push(format!("inspect:{}:{}", cmd.name(), rest.len()));
        }

        #[command(fallback)]
        fn handle_unknown(
            &mut self,
            name: &str,
            args: &[Value],
            kwargs: &HashMap<String, CompositeValue>,
        ) {
            self.log.lock().unwrap().push(format!(
                "fallback:{name}:args={}:kwargs={}",
                args.len(),
                kwargs.len()
            ));
        }
    }

    #[test]
    fn test_macro_kwargs_options_rest_and_fallback() {
        let mut runtime = Runtime::new();
        let (env, log) = AdvancedMacroEnv::new();
        runtime.env_enter(Box::new(env));

        let script = r#"
#move 10 20 speed(1.5) tag("fast")
#move x(3) y(4)
#move 7
#configure "hero" items("sword", "shield") opts(hp: 100, mp: 50)
#choices "Pick one" "A" "B" "C"
#inspect 1 2 3
#custom_dyn "hello" flag(true)
"#;
        runtime.execute_str(script).unwrap();

        let entries = log.lock().unwrap();
        assert_eq!(entries[0], "fallback:@start:args=0:kwargs=0");
        assert_eq!(
            entries[1],
            "move:x=10,y=Some(20),speed=Some(1.5),tag=Some(\"fast\")"
        );
        assert_eq!(entries[2], "move:x=3,y=Some(4),speed=None,tag=None");
        assert_eq!(entries[3], "move:x=7,y=None,speed=None,tag=None");
        assert_eq!(
            entries[4],
            "configure:hero:[\"sword\", \"shield\"]:[(\"hp\", 100), (\"mp\", 50)]:false"
        );
        assert_eq!(entries[5], "choices:Pick one:[\"A\", \"B\", \"C\"]");
        assert_eq!(entries[6], "inspect:inspect:3");
        assert_eq!(entries[7], "fallback:custom_dyn:args=1:kwargs=1");
        assert_eq!(entries[8], "fallback:@end:args=0:kwargs=0");
    }

    #[test]
    fn test_macro_missing_required_and_extra_positional_errors() {
        let mut runtime = Runtime::new();
        let (env, _) = AdvancedMacroEnv::new();
        runtime.env_enter(Box::new(env));

        let err = runtime.execute_str("#move").unwrap_err();
        assert!(
            err.to_string().contains("missing required argument 'x'"),
            "unexpected error: {err}"
        );

        let err = runtime.execute_str("#move 1 2 3").unwrap_err();
        assert!(
            err.to_string().contains("expects at most 2 positional"),
            "unexpected error: {err}"
        );
    }

    struct MacroFlowEnv {
        log: SharedLog,
    }

    impl MacroFlowEnv {
        fn new() -> (Self, SharedLog) {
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
        fn ok_with_result(&mut self) -> Result<()> {
            self.log.lock().unwrap().push("ok".to_string());
            Ok(())
        }

        #[command]
        fn fail_with_result(&mut self) -> Result<()> {
            Err(KoiError::runtime("boom"))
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
}
