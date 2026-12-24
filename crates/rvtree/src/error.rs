//! One error type for the whole crate, sorted by the exit code each failure maps to.
//!
//! The Python reference distinguishes these by exception class; here each class is a
//! variant, and [`Error::exit_code`] is the table `cli.main` used to dispatch on.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// A network-level failure: unreachable, refused, a bad status, a short body.
    Transport(String),
    /// The server answered a Range request with the whole entity.
    RangeNotHonoured(String),
    /// A certificate was rejected. A verdict rather than a hiccup, so never retried.
    Tls(String),
    /// The archive could not be listed or extracted as asked.
    Archive(String),
    /// A parser rejected the bytes it was handed: the stdlib's `tarfile.TarError`,
    /// `zipfile.BadZipFile`, `lzma.LZMAError` and `EOFError` in the reference.
    Parser(String),
    Xz(String),
    SevenZip(String),
    Rar(String),
    /// Headers or data need a password. Exit code 4.
    Encrypted(String),
    /// Refused pending a decision: a single-block .xz, a rangeless server, an
    /// extraction over `--max-fetch`. Exit code 3.
    Refused(String),
    /// The archive asked for more than a limit allows; the message names the flag. Exit
    /// code 3.
    Budget(String),
    /// A spool transfer came up short.
    Spool(String),
    Interrupted,
    Io(std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Refused(_) | Error::Budget(_) => 3,
            Error::Encrypted(_) => 4,
            Error::Interrupted => 130,
            _ => 1,
        }
    }

    /// Whether this is the kind of failure a retry on another circuit could fix.
    pub fn is_retryable(&self) -> bool {
        !matches!(
            self,
            Error::RangeNotHonoured(_) | Error::Tls(_) | Error::Budget(_) | Error::Interrupted
        )
    }

    pub fn transport(msg: impl Into<String>) -> Error {
        Error::Transport(msg.into())
    }

    pub fn archive(msg: impl Into<String>) -> Error {
        Error::Archive(msg.into())
    }

    pub fn parser(msg: impl Into<String>) -> Error {
        Error::Parser(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Transport(m)
            | Error::RangeNotHonoured(m)
            | Error::Tls(m)
            | Error::Archive(m)
            | Error::Parser(m)
            | Error::Xz(m)
            | Error::SevenZip(m)
            | Error::Rar(m)
            | Error::Encrypted(m)
            | Error::Refused(m)
            | Error::Budget(m)
            | Error::Spool(m) => f.write_str(m),
            Error::Interrupted => f.write_str("interrupted"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e)
    }
}
