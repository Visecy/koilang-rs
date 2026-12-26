//! Internal parameter extraction helpers used by `#[command_handler]` macro expansion.

use crate::error::{ArgTarget, KoiError, Result};
use koicore::command::{CompositeValue, Value};
use std::collections::HashMap;

/// Human-readable type name for a [`Value`].
pub fn value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Int(_) => "Int",
        Value::Float(_) => "Float",
        Value::String(_) => "String",
        Value::Bool(_) => "Bool",
    }
}

/// Human-readable type name for a [`CompositeValue`].
pub fn composite_type_name(value: &CompositeValue) -> &'static str {
    match value {
        CompositeValue::Single(v) => value_type_name(v),
        CompositeValue::List(_) => "List",
        CompositeValue::Dict(_) => "Dict",
    }
}

/// Trait implemented for Rust scalar types that can be extracted from a KoiLang [`Value`].
pub trait FromValue: Sized {
    /// Expected type name for diagnostics.
    const EXPECTED: &'static str;

    /// Convert a [`Value`] into `Self`.
    fn from_value(value: &Value, allow_int_to_float: bool) -> std::result::Result<Self, String>;
}

impl FromValue for Value {
    const EXPECTED: &'static str = "Value";

    fn from_value(value: &Value, _allow_int_to_float: bool) -> std::result::Result<Self, String> {
        Ok(value.clone())
    }
}

impl FromValue for String {
    const EXPECTED: &'static str = "String";

    fn from_value(value: &Value, _allow_int_to_float: bool) -> std::result::Result<Self, String> {
        match value {
            Value::String(s) => Ok(s.clone()),
            other => Err(format!("expected String, got {}", value_type_name(other))),
        }
    }
}

impl FromValue for i64 {
    const EXPECTED: &'static str = "Int";

    fn from_value(value: &Value, _allow_int_to_float: bool) -> std::result::Result<Self, String> {
        match value {
            Value::Int(i) => Ok(*i),
            other => Err(format!("expected Int, got {}", value_type_name(other))),
        }
    }
}

impl FromValue for i32 {
    const EXPECTED: &'static str = "Int";

    fn from_value(value: &Value, _allow_int_to_float: bool) -> std::result::Result<Self, String> {
        match value {
            Value::Int(i) => {
                i32::try_from(*i).map_err(|_| format!("integer {} out of range for i32", i))
            }
            other => Err(format!("expected Int, got {}", value_type_name(other))),
        }
    }
}

impl FromValue for usize {
    const EXPECTED: &'static str = "Int";

    fn from_value(value: &Value, _allow_int_to_float: bool) -> std::result::Result<Self, String> {
        match value {
            Value::Int(i) => {
                usize::try_from(*i).map_err(|_| format!("integer {} out of range for usize", i))
            }
            other => Err(format!("expected Int, got {}", value_type_name(other))),
        }
    }
}

impl FromValue for f64 {
    const EXPECTED: &'static str = "Float";

    fn from_value(value: &Value, allow_int_to_float: bool) -> std::result::Result<Self, String> {
        match value {
            Value::Float(f) => Ok(*f),
            Value::Int(i) if allow_int_to_float => Ok(*i as f64),
            other => Err(format!("expected Float, got {}", value_type_name(other))),
        }
    }
}

impl FromValue for f32 {
    const EXPECTED: &'static str = "Float";

    fn from_value(value: &Value, allow_int_to_float: bool) -> std::result::Result<Self, String> {
        match value {
            Value::Float(f) => Ok(*f as f32),
            Value::Int(i) if allow_int_to_float => Ok(*i as f32),
            other => Err(format!("expected Float, got {}", value_type_name(other))),
        }
    }
}

impl FromValue for bool {
    const EXPECTED: &'static str = "Bool";

    fn from_value(value: &Value, _allow_int_to_float: bool) -> std::result::Result<Self, String> {
        match value {
            Value::Bool(b) => Ok(*b),
            other => Err(format!("expected Bool, got {}", value_type_name(other))),
        }
    }
}

fn lookup_scalar<'a>(
    args: &'a [Value],
    kwargs: &'a HashMap<String, CompositeValue>,
    pos_idx: usize,
    name: &str,
    kwarg_only: bool,
) -> Result<Option<(&'a Value, ArgTarget)>> {
    if !kwarg_only && let Some(val) = args.get(pos_idx) {
        return Ok(Some((val, ArgTarget::Positional(pos_idx))));
    }
    match kwargs.get(name) {
        Some(CompositeValue::Single(val)) => Ok(Some((val, ArgTarget::Keyword(name.to_string())))),
        Some(other) => Err(KoiError::argument(
            ArgTarget::Keyword(name.to_string()),
            format!(
                "type mismatch for argument '{}': expected single value, got {}",
                name,
                composite_type_name(other)
            ),
        )),
        None => Ok(None),
    }
}

/// Extract a required scalar argument from `args[pos_idx]` or `kwargs[name]`.
pub fn extract_scalar<T: FromValue>(
    args: &[Value],
    kwargs: &HashMap<String, CompositeValue>,
    pos_idx: usize,
    name: &str,
    kwarg_only: bool,
    allow_int_to_float: bool,
) -> Result<T> {
    let (val, target) =
        lookup_scalar(args, kwargs, pos_idx, name, kwarg_only)?.ok_or_else(|| {
            KoiError::argument(
                ArgTarget::Command,
                format!("missing required argument '{}'", name),
            )
        })?;
    T::from_value(val, allow_int_to_float).map_err(|msg| {
        KoiError::argument(
            target,
            format!("type mismatch for argument '{}': {}", name, msg),
        )
    })
}

/// Extract an optional scalar argument from `args[pos_idx]` or `kwargs[name]`.
pub fn extract_opt_scalar<T: FromValue>(
    args: &[Value],
    kwargs: &HashMap<String, CompositeValue>,
    pos_idx: usize,
    name: &str,
    kwarg_only: bool,
    allow_int_to_float: bool,
) -> Result<Option<T>> {
    match lookup_scalar(args, kwargs, pos_idx, name, kwarg_only)? {
        Some((val, target)) => T::from_value(val, allow_int_to_float)
            .map(Some)
            .map_err(|msg| {
                KoiError::argument(
                    target,
                    format!("type mismatch for argument '{}': {}", name, msg),
                )
            }),
        None => Ok(None),
    }
}

/// Extract a required `&str` argument from `args[pos_idx]` or `kwargs[name]`.
pub fn extract_str<'a>(
    args: &'a [Value],
    kwargs: &'a HashMap<String, CompositeValue>,
    pos_idx: usize,
    name: &str,
    kwarg_only: bool,
) -> Result<&'a str> {
    let (val, target) =
        lookup_scalar(args, kwargs, pos_idx, name, kwarg_only)?.ok_or_else(|| {
            KoiError::argument(
                ArgTarget::Command,
                format!("missing required argument '{}'", name),
            )
        })?;
    match val {
        Value::String(s) => Ok(s.as_str()),
        other => Err(KoiError::argument(
            target,
            format!(
                "type mismatch for argument '{}': expected String, got {}",
                name,
                value_type_name(other)
            ),
        )),
    }
}

/// Extract an optional `&str` argument from `args[pos_idx]` or `kwargs[name]`.
pub fn extract_opt_str<'a>(
    args: &'a [Value],
    kwargs: &'a HashMap<String, CompositeValue>,
    pos_idx: usize,
    name: &str,
    kwarg_only: bool,
) -> Result<Option<&'a str>> {
    match lookup_scalar(args, kwargs, pos_idx, name, kwarg_only)? {
        Some((Value::String(s), _)) => Ok(Some(s.as_str())),
        Some((other, target)) => Err(KoiError::argument(
            target,
            format!(
                "type mismatch for argument '{}': expected String, got {}",
                name,
                value_type_name(other)
            ),
        )),
        None => Ok(None),
    }
}

/// Extract a required `Vec<T>` from `kwargs[name]` (`CompositeValue::List`).
pub fn extract_list<T: FromValue>(
    kwargs: &HashMap<String, CompositeValue>,
    name: &str,
    allow_int_to_float: bool,
) -> Result<Vec<T>> {
    match kwargs.get(name) {
        Some(CompositeValue::List(items)) => items
            .iter()
            .enumerate()
            .map(|(i, v)| {
                T::from_value(v, allow_int_to_float).map_err(|msg| {
                    KoiError::argument(
                        ArgTarget::Keyword(name.to_string()),
                        format!("type mismatch for argument '{}'[{}]: {}", name, i, msg),
                    )
                })
            })
            .collect(),
        Some(other) => Err(KoiError::argument(
            ArgTarget::Keyword(name.to_string()),
            format!(
                "type mismatch for argument '{}': expected List, got {}",
                name,
                composite_type_name(other)
            ),
        )),
        None => Err(KoiError::argument(
            ArgTarget::Command,
            format!("missing required argument '{}'", name),
        )),
    }
}

/// Extract an optional `Vec<T>` from `kwargs[name]` (`CompositeValue::List`).
pub fn extract_opt_list<T: FromValue>(
    kwargs: &HashMap<String, CompositeValue>,
    name: &str,
    allow_int_to_float: bool,
) -> Result<Option<Vec<T>>> {
    if !kwargs.contains_key(name) {
        return Ok(None);
    }
    extract_list(kwargs, name, allow_int_to_float).map(Some)
}

/// Extract a required `HashMap<String, T>` from `kwargs[name]` (`CompositeValue::Dict`).
pub fn extract_dict<T: FromValue>(
    kwargs: &HashMap<String, CompositeValue>,
    name: &str,
    allow_int_to_float: bool,
) -> Result<HashMap<String, T>> {
    match kwargs.get(name) {
        Some(CompositeValue::Dict(entries)) => {
            let mut map = HashMap::with_capacity(entries.len());
            for (k, v) in entries {
                let converted = T::from_value(v, allow_int_to_float).map_err(|msg| {
                    KoiError::argument(
                        ArgTarget::Keyword(name.to_string()),
                        format!("type mismatch for argument '{}'[{}]: {}", name, k, msg),
                    )
                })?;
                map.insert(k.clone(), converted);
            }
            Ok(map)
        }
        Some(other) => Err(KoiError::argument(
            ArgTarget::Keyword(name.to_string()),
            format!(
                "type mismatch for argument '{}': expected Dict, got {}",
                name,
                composite_type_name(other)
            ),
        )),
        None => Err(KoiError::argument(
            ArgTarget::Command,
            format!("missing required argument '{}'", name),
        )),
    }
}

/// Extract an optional `HashMap<String, T>` from `kwargs[name]` (`CompositeValue::Dict`).
pub fn extract_opt_dict<T: FromValue>(
    kwargs: &HashMap<String, CompositeValue>,
    name: &str,
    allow_int_to_float: bool,
) -> Result<Option<HashMap<String, T>>> {
    if !kwargs.contains_key(name) {
        return Ok(None);
    }
    extract_dict(kwargs, name, allow_int_to_float).map(Some)
}

/// Extract a required [`CompositeValue`] from `kwargs[name]`.
pub fn extract_composite(
    kwargs: &HashMap<String, CompositeValue>,
    name: &str,
) -> Result<CompositeValue> {
    kwargs.get(name).cloned().ok_or_else(|| {
        KoiError::argument(
            ArgTarget::Command,
            format!("missing required argument '{}'", name),
        )
    })
}

/// Extract an optional [`CompositeValue`] from `kwargs[name]`.
pub fn extract_opt_composite(
    kwargs: &HashMap<String, CompositeValue>,
    name: &str,
) -> Result<Option<CompositeValue>> {
    Ok(kwargs.get(name).cloned())
}

/// Collect remaining positional arguments starting at `start_idx` into a `Vec<T>`.
pub fn extract_rest<T: FromValue>(
    args: &[Value],
    start_idx: usize,
    name: &str,
    allow_int_to_float: bool,
) -> Result<Vec<T>> {
    let slice = args.get(start_idx..).unwrap_or(&[]);
    slice
        .iter()
        .enumerate()
        .map(|(i, v)| {
            T::from_value(v, allow_int_to_float).map_err(|msg| {
                KoiError::argument(
                    ArgTarget::Positional(start_idx + i),
                    format!(
                        "type mismatch for variadic argument '{}'[{}]: {}",
                        name,
                        start_idx + i,
                        msg
                    ),
                )
            })
        })
        .collect()
}

/// Validate that no excess positional arguments were supplied.
pub fn check_max_positional(cmd_name: &str, args: &[Value], max: usize) -> Result<()> {
    if args.len() > max {
        return Err(KoiError::argument(
            ArgTarget::Positional(max),
            format!(
                "command '{}' expects at most {} positional argument(s), got {}",
                cmd_name,
                max,
                args.len()
            ),
        ));
    }
    Ok(())
}
