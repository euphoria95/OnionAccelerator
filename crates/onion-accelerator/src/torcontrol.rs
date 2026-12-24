//! A control-port client that speaks only what the farm needs. Port of
//! `oacore/torcontrol.py`.
//!
//! AUTHENTICATE with the cookie, GETINFO for bootstrap and circuits, SIGNAL NEWNYM and
//! SHUTDOWN, and the reply grammar from the control-spec: `250-key=value` mid-lines,
//! `250+key=` then data lines ended by a lone `.`, and a final `250 OK`; anything else is an
//! error code. It connects to a Unix ControlSocket, so access is whatever the filesystem
//! says: the socket and the cookie are 0600 in a 0700 directory.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

/// Tor refused a command, or could not be reached. `code` is its reply code, 0 if none.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlError {
    pub code: u32,
    pub message: String,
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.code, self.message)
    }
}

impl std::error::Error for ControlError {}

fn unreachable(message: String) -> ControlError {
    ControlError { code: 0, message }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BootstrapPhase {
    pub progress: u32,
    pub tag: String,
    pub summary: String,
    pub severity: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Circuit {
    pub id: String,
    pub status: String,
    pub path: Vec<String>,
    pub fields: BTreeMap<String, String>,
}

/// KEY=value pairs, with a quoted value unquoted.
fn args(text: &str) -> BTreeMap<String, String> {
    static ARG: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(\w+)=("(?:[^"\\]|\\.)*"|\S*)"#).expect("a valid pattern")
    });
    ARG.captures_iter(text)
        .map(|c| {
            let value = &c[2];
            let value = match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
                Some(inner) => inner.replace("\\\"", "\""),
                None => value.to_string(),
            };
            (c[1].to_string(), value)
        })
        .collect()
}

/// Connect without waiting: a tor that is stopped and has a full backlog must not hang the
/// caller, and `UnixStream::connect` has no timeout to give.
fn connect(path: &Path) -> std::io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: sockaddr_un is plain data, and all zeroes is a valid one.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "AF_UNIX path too long",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    // SAFETY: socket() takes no pointers; the descriptor is owned by `stream` from here on.
    let stream = unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        UnixStream::from_raw_fd(fd)
    };
    stream.set_nonblocking(true)?;
    // SAFETY: `addr` outlives the call and its length is its own size.
    let failed = unsafe {
        libc::connect(
            stream.as_raw_fd(),
            (&raw const addr).cast(),
            std::mem::size_of_val(&addr) as libc::socklen_t,
        )
    } != 0;
    if failed {
        return Err(std::io::Error::last_os_error());
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// One authenticated control connection.
pub struct Controller {
    stream: BufReader<UnixStream>,
}

impl Controller {
    pub fn open(
        socket: &Path,
        cookie: &Path,
        timeout: Duration,
    ) -> Result<Controller, ControlError> {
        let cookie = std::fs::read(cookie)
            .map_err(|e| unreachable(format!("cannot read the cookie: {e}")))?;
        let stream = connect(socket)
            .and_then(|s| {
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))?;
                Ok(s)
            })
            .map_err(|e| unreachable(format!("cannot connect to {}: {e}", socket.display())))?;
        let mut controller = Controller {
            stream: BufReader::new(stream),
        };
        let hex: String = cookie.iter().map(|b| format!("{b:02x}")).collect();
        controller.request(&format!("AUTHENTICATE {hex}"))?;
        Ok(controller)
    }

    /// Send one command; its entries, or an error on a reply that is not a success.
    fn request(&mut self, command: &str) -> Result<Vec<String>, ControlError> {
        self.stream
            .get_mut()
            .write_all(format!("{command}\r\n").as_bytes())
            .map_err(|e| unreachable(format!("control connection failed: {e}")))?;
        let mut entries = Vec::new();
        loop {
            let line = self.line("")?;
            let bytes = line.as_bytes();
            if bytes.len() < 4 || !bytes[..3].iter().all(u8::is_ascii_digit) || !bytes[3].is_ascii()
            {
                return Err(unreachable(format!("unparseable reply: {line:?}")));
            }
            let code: u32 = line[..3].parse().expect("three digits");
            let text = line[4..].to_string();
            match bytes[3] {
                b'+' => {
                    let mut data = Vec::new();
                    loop {
                        let more = self.line(" mid-reply")?;
                        if more == "." {
                            break;
                        }
                        // A data line that starts with a dot comes with one more.
                        data.push(match more.strip_prefix("..") {
                            Some(rest) => format!(".{rest}"),
                            None => more,
                        });
                    }
                    entries.push(text + &data.join("\n"));
                }
                b'-' => entries.push(text),
                _ if code / 100 != 2 => {
                    return Err(ControlError {
                        code,
                        message: text,
                    })
                }
                _ => return Ok(entries),
            }
        }
    }

    fn line(&mut self, whence: &str) -> Result<String, ControlError> {
        let mut raw = Vec::new();
        self.stream
            .read_until(b'\n', &mut raw)
            .map_err(|e| unreachable(format!("control connection failed: {e}")))?;
        if raw.is_empty() {
            return Err(unreachable(format!(
                "tor closed the control connection{whence}"
            )));
        }
        let text = String::from_utf8_lossy(&raw);
        Ok(text.trim_end_matches(['\r', '\n']).to_string())
    }

    pub fn getinfo(&mut self, key: &str) -> Result<String, ControlError> {
        self.request(&format!("GETINFO {key}"))?
            .iter()
            .find_map(|e| e.strip_prefix(key)?.strip_prefix('='))
            .map(String::from)
            .ok_or_else(|| unreachable(format!("GETINFO {key}: no value in the reply")))
    }

    /// `NOTICE BOOTSTRAP PROGRESS=100 TAG=done SUMMARY="Done"`, as a record.
    pub fn bootstrap_phase(&mut self) -> Result<BootstrapPhase, ControlError> {
        let line = self.getinfo("status/bootstrap-phase")?;
        let fields = args(&line);
        let text = |key: &str| fields.get(key).cloned().unwrap_or_default();
        Ok(BootstrapPhase {
            progress: text("PROGRESS").parse().unwrap_or(0),
            tag: text("TAG"),
            summary: text("SUMMARY"),
            severity: line.split_whitespace().next().unwrap_or("").to_string(),
        })
    }

    /// One record per line of `circuit-status`: id, status, path, and the KEY=values.
    pub fn circuits(&mut self) -> Result<Vec<Circuit>, ControlError> {
        let status = self.getinfo("circuit-status")?;
        Ok(status
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let (id, status) = (parts.next()?, parts.next()?);
                let path = parts.next().filter(|p| !p.contains('='));
                Some(Circuit {
                    id: id.to_string(),
                    status: status.to_string(),
                    path: path.map_or(Vec::new(), |p| p.split(',').map(String::from).collect()),
                    fields: args(line),
                })
            })
            .collect())
    }

    pub fn newnym(&mut self) -> Result<(), ControlError> {
        self.request("SIGNAL NEWNYM").map(drop)
    }

    /// Ask tor to exit. It may close the socket without a reply, which is success.
    pub fn shutdown(&mut self) -> Result<(), ControlError> {
        match self.request("SIGNAL SHUTDOWN") {
            Err(e) if e.code != 0 => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// A control port that answers each command with the next of `replies`, then hangs up.
    fn served(
        replies: &'static [&'static str],
    ) -> (tempfile::TempDir, Result<Controller, ControlError>) {
        let dir = tempfile::tempdir().unwrap();
        let (socket, cookie) = (dir.path().join("s"), dir.path().join("c"));
        std::fs::write(&cookie, [0xab, 0x01]).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let mut conn = BufReader::new(listener.accept().unwrap().0);
            for reply in replies {
                let mut line = String::new();
                conn.read_line(&mut line).unwrap();
                conn.get_mut().write_all(reply.as_bytes()).unwrap();
            }
        });
        let controller = Controller::open(&socket, &cookie, Duration::from_millis(300));
        (dir, controller)
    }

    #[test]
    fn data_replies_are_undotted_and_quotes_undone() {
        let (_dir, ctl) = served(&[
            "250 OK\r\n",
            "250+circuit-status=\r\n1 BUILT $A~a,$B~b PURPOSE=GENERAL\r\n..odd\r\n2 LAUNCHED PURPOSE=X\r\n.\r\n250 OK\r\n",
            "250-status/bootstrap-phase=WARN BOOTSTRAP PROGRESS=10 TAG=conn SUMMARY=\"a \\\"b\\\" c\"\r\n250 OK\r\n",
        ]);
        let mut ctl = ctl.unwrap();
        let circuits = ctl.circuits().unwrap();
        assert_eq!(circuits.len(), 2, "a line of one word is not a circuit");
        assert_eq!(circuits[0].path, ["$A~a", "$B~b"]);
        assert_eq!(circuits[1].path, Vec::<String>::new());
        assert_eq!(circuits[1].fields["PURPOSE"], "X");
        let phase = ctl.bootstrap_phase().unwrap();
        assert_eq!((phase.progress, phase.summary.as_str()), (10, "a \"b\" c"));
        assert_eq!(phase.severity, "WARN");
    }

    #[test]
    fn refusals_carry_tors_code_and_nonsense_none() {
        let (_dir, ctl) = served(&["515 Bad authentication\r\n"]);
        assert_eq!(ctl.err().unwrap().code, 515);
        let (_dir, ctl) = served(&["250 OK\r\n", "xyz\r\n"]);
        let e = ctl.unwrap().getinfo("k").unwrap_err();
        assert_eq!((e.code, e.message.contains("unparseable")), (0, true));
        let (_dir, ctl) = served(&["250 OK\r\n", ""]);
        assert!(ctl.unwrap().shutdown().is_ok(), "hanging up is an answer");
    }

    #[test]
    fn a_tor_that_never_answers_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, cookie) = (dir.path().join("s"), dir.path().join("c"));
        std::fs::write(&cookie, b"x").unwrap();
        let _listener = UnixListener::bind(&socket).unwrap(); // never accepts
        let started = std::time::Instant::now();
        // Past its backlog, connecting itself would block for ever.
        let held: Vec<_> = (0..200).map_while(|_| connect(&socket).ok()).collect();
        assert!(!held.is_empty());
        let e = Controller::open(&socket, &cookie, Duration::from_millis(200));
        assert_eq!(e.err().unwrap().code, 0);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
