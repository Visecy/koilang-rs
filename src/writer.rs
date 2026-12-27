//! Writer for programmatic KoiLang generation.
//!
//! This module provides the [`Writer`] struct which allows programmatic
//! generation of KoiLang scripts with support for formatting options,
//! scoped option overrides, parameter-level formatting, and indentation management.
//!
//! # Examples
//!
//! ```rust
//! use koilang::Writer;
//! use std::collections::HashMap;
//!
//! let mut buffer = Vec::new();
//! let mut writer = Writer::new(&mut buffer, None).unwrap();
//!
//! writer.command("hello", &["World".into()], &HashMap::new()).unwrap();
//! writer.text("Some text content").unwrap();
//! ```

use crate::error::{KoiError, Result};
use koicore::command::{Command, CompositeValue, Parameter, Value};
use koicore::writer::{FormatterOptions, ParamFormatSelector, Writer as CoreWriter, WriterConfig};
use std::collections::{HashMap, HashSet};
use std::io::Write;

/// Writer for generating KoiLang output.
///
/// # Examples
///
/// ```rust
/// use koilang::Writer;
/// use std::collections::HashMap;
///
/// let mut buffer = Vec::new();
/// let mut writer = Writer::new(&mut buffer, None).unwrap();
///
/// writer.command("character", &["Alice".into(), "Hello!".into()], &HashMap::new()).unwrap();
/// writer.text("This is narrative text.").unwrap();
/// drop(writer);
///
/// let output = String::from_utf8(buffer).unwrap();
/// assert!(output.contains("#character"));
/// ```
pub struct Writer<W: Write> {
    /// The underlying koicore writer.
    core_writer: CoreWriter<W>,

    /// Stack of temporary formatting options.
    options_stack: Vec<(FormatterOptions, Option<HashSet<String>>)>,
}

/// Proxy for writing with temporary formatting options.
///
/// # Examples
///
/// ```rust
/// use koilang::{FormatterOptions, Writer};
/// use std::collections::HashMap;
///
/// let mut buffer = Vec::new();
/// let mut writer = Writer::new(&mut buffer, None).unwrap();
///
/// let opts = FormatterOptions::default();
/// writer.with_options(opts, None).command("test", &[], &HashMap::new()).unwrap();
/// ```
pub struct OptionsProxy<'a, W: Write> {
    writer: &'a mut Writer<W>,
    options: FormatterOptions,
    targets: Option<HashSet<String>>,
}

impl<W: Write> Writer<W> {
    /// Create a new writer.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use koilang::Writer;
    ///
    /// let mut buffer = Vec::new();
    /// let mut writer = Writer::new(&mut buffer, None).unwrap();
    /// ```
    pub fn new(writer: W, config: Option<WriterConfig>) -> Result<Self> {
        let core_config = config.unwrap_or_default();
        let core_writer = CoreWriter::new(writer, core_config);

        Ok(Self {
            core_writer,
            options_stack: Vec::new(),
        })
    }

    /// Flush the underlying writer.
    pub fn flush(&mut self) -> Result<()> {
        self.core_writer
            .as_mut()
            .flush()
            .map_err(|e| KoiError::runtime(format!("Failed to flush writer: {}", e)))
    }

    /// Write a newline.
    pub fn newline(&mut self) -> Result<()> {
        self.core_writer
            .newline()
            .map_err(|e| KoiError::runtime(format!("Failed to write newline: {}", e)))
    }

    /// Increase the indentation level.
    pub fn inc_indent(&mut self) {
        self.core_writer.inc_indent();
    }

    /// Decrease the indentation level.
    pub fn dec_indent(&mut self) {
        self.core_writer.dec_indent();
    }

    /// Get the current indentation level.
    pub fn get_indent(&self) -> usize {
        self.core_writer.get_indent()
    }

    /// Execute a closure with increased indentation, restoring indentation afterward.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use koilang::Writer;
    /// use std::collections::HashMap;
    ///
    /// let mut buffer = Vec::new();
    /// let mut writer = Writer::new(&mut buffer, None).unwrap();
    ///
    /// writer.indent_scope(|w| {
    ///     w.command("inner", &[], &HashMap::new()).unwrap();
    /// });
    /// ```
    pub fn indent_scope<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.inc_indent();
        let result = f(self);
        self.dec_indent();
        result
    }

    /// Execute a closure with temporary formatting options pushed onto `options_stack`.
    ///
    /// Options apply to all commands matching `target_commands` (or all commands when `None`)
    /// until the closure returns.
    pub fn options_scope<F, R>(
        &mut self,
        options: FormatterOptions,
        target_commands: Option<Vec<String>>,
        f: F,
    ) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        let targets = target_commands.map(|v| v.into_iter().collect());
        self.options_stack.push((options, targets));
        let result = f(self);
        self.options_stack.pop();
        result
    }

    /// Create a proxy for writing individual commands with temporary formatting options.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use koilang::{FormatterOptions, Writer};
    /// use std::collections::HashMap;
    ///
    /// let mut buffer = Vec::new();
    /// let mut writer = Writer::new(&mut buffer, None).unwrap();
    ///
    /// let opts = FormatterOptions::default();
    /// writer.with_options(opts, Some(vec!["special".to_string()]))
    ///     .command("special", &[], &HashMap::new())
    ///     .unwrap();
    /// ```
    pub fn with_options(
        &mut self,
        options: FormatterOptions,
        target_commands: Option<Vec<String>>,
    ) -> OptionsProxy<'_, W> {
        let targets = target_commands.map(|v| v.into_iter().collect());
        OptionsProxy {
            writer: self,
            options,
            targets,
        }
    }

    fn active_options_for(&self, cmd_name: &str) -> Option<FormatterOptions> {
        self.options_stack.iter().rev().find_map(|(opts, targets)| {
            if targets.as_ref().is_none_or(|t| t.contains(cmd_name)) {
                Some(opts.clone())
            } else {
                None
            }
        })
    }

    /// Write a command using active scoped options or default config.
    pub fn write_command(&mut self, command: &Command) -> Result<()> {
        let active_options = self.active_options_for(command.name());
        self.write_command_with_options(command, active_options.as_ref(), None)
    }

    /// Write a command with explicit command-level and/or parameter-level formatting options.
    pub fn write_command_with_options(
        &mut self,
        command: &Command,
        options: Option<&FormatterOptions>,
        param_options: Option<&HashMap<ParamFormatSelector, &FormatterOptions>>,
    ) -> Result<()> {
        self.core_writer
            .write_command_with_options(command, options, param_options)
            .map_err(|e| KoiError::runtime(format!("Failed to write command: {}", e)))
    }

    /// Write a command with positional and named/composite arguments.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use koilang::Writer;
    /// use std::collections::HashMap;
    ///
    /// let mut buffer = Vec::new();
    /// let mut writer = Writer::new(&mut buffer, None).unwrap();
    ///
    /// writer.command("greet", &["Alice".into()], &HashMap::new()).unwrap();
    /// ```
    pub fn command(
        &mut self,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, CompositeValue>,
    ) -> Result<()> {
        let params = build_params(args, kwargs);
        let cmd = Command::new(name, params);
        self.write_command(&cmd)
    }

    /// Write text content.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use koilang::Writer;
    ///
    /// let mut buffer = Vec::new();
    /// let mut writer = Writer::new(&mut buffer, None).unwrap();
    ///
    /// writer.text("This is narrative text.").unwrap();
    /// ```
    pub fn text(&mut self, content: &str) -> Result<()> {
        let cmd = Command::new_text(content);
        self.write_command(&cmd)
    }

    /// Write an annotation.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use koilang::Writer;
    ///
    /// let mut buffer = Vec::new();
    /// let mut writer = Writer::new(&mut buffer, None).unwrap();
    ///
    /// writer.annotation("This is an annotation.").unwrap();
    /// ```
    pub fn annotation(&mut self, content: &str) -> Result<()> {
        let cmd = Command::new_annotation(content);
        self.write_command(&cmd)
    }
}

impl<'a, W: Write> OptionsProxy<'a, W> {
    /// Write a command with the temporary formatting options.
    pub fn command(
        &mut self,
        name: &str,
        args: &[Value],
        kwargs: &HashMap<String, CompositeValue>,
    ) -> Result<()> {
        if self.targets.as_ref().is_none_or(|t| t.contains(name)) {
            let params = build_params(args, kwargs);
            let cmd = Command::new(name, params);
            self.writer
                .core_writer
                .write_command_with_options(&cmd, Some(&self.options), None)
                .map_err(|e| KoiError::runtime(format!("Failed to write command: {}", e)))?;
        } else {
            self.writer.command(name, args, kwargs)?;
        }
        Ok(())
    }

    /// Write text content with the temporary formatting options.
    pub fn text(&mut self, content: &str) -> Result<()> {
        let cmd = Command::new_text(content);
        self.writer
            .core_writer
            .write_command_with_options(&cmd, Some(&self.options), None)
            .map_err(|e| KoiError::runtime(format!("Failed to write text: {}", e)))
    }

    /// Write an annotation with the temporary formatting options.
    pub fn annotation(&mut self, content: &str) -> Result<()> {
        let cmd = Command::new_annotation(content);
        self.writer
            .core_writer
            .write_command_with_options(&cmd, Some(&self.options), None)
            .map_err(|e| KoiError::runtime(format!("Failed to write annotation: {}", e)))
    }
}

impl<W: Write> Drop for Writer<W> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// Build parameters from positional and named/composite arguments.
fn build_params(args: &[Value], kwargs: &HashMap<String, CompositeValue>) -> Vec<Parameter> {
    let mut params: Vec<Parameter> = args.iter().cloned().map(Parameter::from).collect();

    let mut keys: Vec<&String> = kwargs.keys().collect();
    keys.sort();
    for k in keys {
        params.push(Parameter::Composite(k.clone(), kwargs[k].clone()));
    }

    params
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    struct FlushSpy {
        buf: Vec<u8>,
        flushes: Arc<Mutex<usize>>,
    }

    impl Write for FlushSpy {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            *self.flushes.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[test]
    fn test_writer_new_and_indent() {
        let mut buffer = Vec::new();
        let mut writer = Writer::new(&mut buffer, None).unwrap();
        assert_eq!(writer.get_indent(), 0);
        writer.indent_scope(|w| {
            assert_eq!(w.get_indent(), 1);
            w.command("inner", &[], &HashMap::new()).unwrap();
        });
        assert_eq!(writer.get_indent(), 0);
        drop(writer);
        let out = String::from_utf8(buffer).unwrap();
        assert_eq!(out, "    #inner\n");
    }

    #[test]
    fn test_writer_flush_delegates() {
        let flushes = Arc::new(Mutex::new(0));
        let spy = FlushSpy {
            buf: Vec::new(),
            flushes: flushes.clone(),
        };
        let mut writer = Writer::new(spy, None).unwrap();
        writer.text("hi").unwrap();
        writer.flush().unwrap();
        assert_eq!(*flushes.lock().unwrap(), 1);
    }

    #[test]
    fn test_writer_options_scope_and_composite_kwargs() {
        let mut buffer = Vec::new();
        let mut writer = Writer::new(&mut buffer, None).unwrap();

        let opts = FormatterOptions {
            force_quotes_for_vars: true,
            ..Default::default()
        };

        writer.options_scope(opts, Some(vec!["quoted".into()]), |w| {
            w.command("quoted", &["Alice".into()], &HashMap::new())
                .unwrap();
            w.command("plain", &["Alice".into()], &HashMap::new())
                .unwrap();
        });

        let mut kwargs = HashMap::new();
        kwargs.insert(
            "tags".to_string(),
            CompositeValue::List(vec!["a".into(), "b".into()]),
        );
        kwargs.insert(
            "meta".to_string(),
            CompositeValue::Dict(vec![("hp".into(), 10i64.into())]),
        );
        writer.command("actor", &["Hero".into()], &kwargs).unwrap();
        drop(writer);

        let out = String::from_utf8(buffer).unwrap();
        assert!(out.contains("#quoted \"Alice\"\n"), "got: {out}");
        assert!(out.contains("#plain Alice\n"), "got: {out}");
        assert!(out.contains("tags(a, b)"), "got: {out}");
        assert!(out.contains("meta(hp: 10)"), "got: {out}");
    }

    #[test]
    fn test_writer_param_options() {
        let mut buffer = Vec::new();
        let mut writer = Writer::new(&mut buffer, None).unwrap();
        let cmd = Command::new(
            "fmt",
            vec![Parameter::from("Alice"), Parameter::from("Bob")],
        );
        let quoted = FormatterOptions {
            force_quotes_for_vars: true,
            ..Default::default()
        };
        let mut param_opts = HashMap::new();
        param_opts.insert(ParamFormatSelector::Position(1), &quoted);

        writer
            .write_command_with_options(&cmd, None, Some(&param_opts))
            .unwrap();
        drop(writer);

        let out = String::from_utf8(buffer).unwrap();
        assert_eq!(out, "#fmt Alice \"Bob\"\n");
    }
}
