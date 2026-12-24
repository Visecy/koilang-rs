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

/// Trait for types that can handle KoiLang commands.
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
