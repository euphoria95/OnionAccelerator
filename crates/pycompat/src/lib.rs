//! The parts of Python's behaviour the port has to reproduce exactly rather than
//! approximate, because the reference's output or its notion of identity depends on them.

pub mod parse;
pub mod text;

pub use parse::*;
pub use text::{
    py_float, py_int, py_isdigit, py_isspace, py_lstrip, py_os_error, py_repr, py_rstrip, py_split,
    py_splitlines, py_strip,
};
