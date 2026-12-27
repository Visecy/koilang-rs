//! Command handler trait for KoiLang environments.
//!
//! This module defines the [`CommandHandler`] trait that all environments must implement
//! to handle KoiLang commands. The trait uses static dispatch for performance.
//!
//! # Examples
//!
//! ## Manual Implementation
//!
//! ```rust
//! use koilang::{CommandHandler, CompositeValue, DispatchResult, KoiError, Runtime, Value};
//! use std::collections::HashMap;
//!
//! struct MyEnvironment {
//!     counter: i32,
//! }
//!
//! impl CommandHandler for MyEnvironment {
//!     fn handle_command(
//!         &mut self,
//!         name: &str,
//!         args: &[Value],
//!         _kwargs: &HashMap<String, CompositeValue>,
//!         _runtime: &mut Runtime,
//!     ) -> DispatchResult {
//!         match name {
//!             "increment" => {
//!                 self.counter += 1;
//!                 println!("Counter: {}", self.counter);
//!                 DispatchResult::Continue
//!             }
//!             "@start" => {
//!                 println!("Environment started");
//!                 DispatchResult::Continue
//!             }
//!             "@end" => {
//!                 println!("Environment ended");
//!                 DispatchResult::Continue
//!             }
//!             "@text" => {
//!                 let content = args
//!                     .first()
//!                     .map(|v| match v {
//!                         Value::String(s) => s.as_str(),
//!                         _ => "",
//!                     })
//!                     .unwrap_or("");
//!                 println!("Text: {}", content);
//!                 DispatchResult::Continue
//!             }
//!             _ => DispatchResult::Error(KoiError::command_not_found(name)),
//!         }
//!     }
//! }
//! ```

use crate::error::DispatchResult;
use crate::runtime::Runtime;
use koicore::command::{CompositeValue, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

/// Runtime-agnostic boxed `Send` future type used by async handlers and async middlewares.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Trait for types that can handle KoiLang commands synchronously.
///
/// This trait is the core abstraction for environments that can process
/// KoiLang commands. All commands (regular, lifecycle hooks, text content,
/// annotations) are handled uniformly through the [`CommandHandler::handle_command`] method.
pub trait CommandHandler: Send + 'static {
    /// Handle a command by name with given positional and named/composite parameters.
    fn handle_command(
        &mut self,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, CompositeValue>,
        runtime: &mut Runtime,
    ) -> DispatchResult;
}

/// Trait for types that handle KoiLang commands asynchronously.
///
/// Completely runtime-agnostic: works with any async executor (`tokio`, `async-std`,
/// `smol`, `futures::executor`, or custom polling loops) via [`BoxFuture`].
///
/// Can be implemented manually or generated automatically by `#[command_handler]`
/// whenever an `impl` block contains `async fn` `#[command]` methods (or is marked
/// `#[command_handler(async)]`).
pub trait AsyncCommandHandler: Send + 'static {
    /// Handle a command asynchronously with given positional and named/composite parameters.
    fn handle_command_async<'a>(
        &'a mut self,
        name: &'a str,
        args: &'a [Value],
        kwargs: &'a HashMap<String, CompositeValue>,
        runtime: &'a mut Runtime,
    ) -> BoxFuture<'a, DispatchResult>;

    /// Fast-path check indicating whether this handler may handle `name`.
    ///
    /// Defaults to `true`. Macro-generated handlers without a `fallback` command override
    /// this with an exact match so synchronous execution can cleanly skip unrelated async
    /// environments on the stack.
    fn can_handle(&self, _name: &str) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::KoiError;

    struct TestHandler {
        last_command: Option<String>,
    }

    impl CommandHandler for TestHandler {
        fn handle_command(
            &mut self,
            name: &str,
            _args: &[Value],
            _kwargs: &HashMap<String, CompositeValue>,
            _runtime: &mut Runtime,
        ) -> DispatchResult {
            self.last_command = Some(name.to_string());
            if name == "fail" {
                DispatchResult::Error(KoiError::runtime("test failure"))
            } else {
                DispatchResult::Continue
            }
        }
    }

    #[test]
    fn test_handler_dispatch() {
        let mut handler = TestHandler { last_command: None };
        let mut runtime = Runtime::new();

        let result = handler.handle_command("test", &[], &HashMap::new(), &mut runtime);
        assert!(matches!(result, DispatchResult::Continue));
        assert_eq!(handler.last_command, Some("test".to_string()));
    }

    #[test]
    fn test_handler_error() {
        let mut handler = TestHandler { last_command: None };
        let mut runtime = Runtime::new();

        let result = handler.handle_command("fail", &[], &HashMap::new(), &mut runtime);
        assert!(matches!(result, DispatchResult::Error(_)));
    }
}
