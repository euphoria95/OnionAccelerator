//! Python's view of a JSON or TOML value: truthiness, `str()`, `int()`, `float()`.
//!
//! Template options and JSON listing rows are `Any` in the reference, and what it does
//! with them is whatever Python does: `str(True)` is "True", `bool([])` is False, and
//! `int("12")` is 12. The port keeps both kinds of document as `serde_json::Value` and
//! asks these helpers the questions the reference asks the interpreter.

use pycompat::{py_float, py_int, py_repr};
use rvtree::pyjson::py_float as float_repr;
use serde_json::Value;

/// `bool(value)`.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `bool(mapping.get(key))`.
pub fn truthy_opt(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

fn number_str(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        float_repr(n.as_f64().unwrap_or(0.0))
    }
}

/// `repr(value)`.
pub fn py_repr_value(v: &Value) -> String {
    match v {
        Value::String(s) => py_repr(s),
        other => py_str(other),
    }
}

/// `str(value)`.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => number_str(n),
        Value::String(s) => s.clone(),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(py_repr_value).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", py_repr(k), py_repr_value(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `type(value).__name__`.
pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `int(value)`, or the reason Python would refuse it.
pub fn py_int_of(v: &Value) -> Result<i64, String> {
    match v {
        Value::Bool(b) => Ok(*b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Ok(i),
            None => Ok(n.as_f64().unwrap_or(0.0).trunc() as i64),
        },
        Value::String(s) => py_int(s)
            .ok_or_else(|| format!("invalid literal for int() with base 10: {}", py_repr(s))),
        other => Err(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            type_name(other)
        )),
    }
}

/// `float(value)`, or the reason Python would refuse it.
pub fn py_float_of(v: &Value) -> Result<f64, String> {
    match v {
        Value::Bool(b) => Ok(*b as i64 as f64),
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => {
            py_float(s).ok_or_else(|| format!("could not convert string to float: {}", py_repr(s)))
        }
        other => Err(format!(
            "float() argument must be a string or a real number, not '{}'",
            type_name(other)
        )),
    }
}

/// `str(mapping.get(key) or "")`: the shape the strategies read most options in.
pub fn opt_str(spec: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    spec.get(key).filter(|v| truthy(v)).map(py_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn str_and_repr_are_pythons() {
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!(2.0)), "2.0");
        assert_eq!(py_str(&json!(["a", 1, null])), "['a', 1, None]");
        assert_eq!(py_str(&json!({"k": "v"})), "{'k': 'v'}");
        assert_eq!(py_int_of(&json!(3.9)), Ok(3));
        assert_eq!(py_int_of(&json!(" 1_0 ")), Ok(10));
        assert!(py_int_of(&json!([1])).is_err());
        assert!(!truthy(&json!(0.0)) && truthy(&json!("0")));
    }
}
