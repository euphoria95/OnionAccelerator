//! HTTP the way the reference's `requests` calls make it, over one SOCKS5 endpoint.
//!
//! - One agent per call, as `requests.get` without a session opens its own pool; the
//!   size probe shares one across its ladder, as its `Session` does.
//! - `socks5h` with no credential: the download modes never isolated circuits per
//!   request, and adding a SOCKS username would change which circuits Tor uses.
//! - TLS is not verified (`verify=False`): an onion service is its own authentication.
//! - `requests`' default headers, so a target that fingerprints clients cannot tell the
//!   two apart, and urllib3's decoding of whatever `Content-Encoding` those headers
//!   invite. A gzip'd `.txt` is written decoded, as `iter_content` writes it.

use crate::config::TOR_SOCKS_REPLIES;
use std::io::{BufRead, BufReader, Read};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// `requests.models.DEFAULT_REDIRECT_LIMIT`
const MAX_REDIRECTS: u32 = 30;
/// What `requests` advertises on this host (urllib3 with brotli and zstd available).
pub const ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";

static TLS: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| {
    rvtree::transport::http::tls_config(&rvtree::transport::Verify::Off)
        .expect("a TLS config that verifies nothing cannot fail to build")
});

/// Why a request produced no response at all.
#[derive(Debug, Clone)]
pub struct NetError {
    /// requests' `ConnectionError` family: the proxy or the endpoint is unreachable.
    /// Everything else (a read timeout, too many redirects, a malformed reply) is not.
    pub connect: bool,
    pub message: String,
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NetError {}

/// A response with its headers read and its body (decoded) still on the wire.
pub struct Response {
    pub status: u16,
    /// Lower-cased names, in arrival order.
    pub headers: Vec<(String, String)>,
    body: Box<dyn Read + Send>,
}

impl Response {
    /// A header as `requests` reports it: repeated fields joined with ", ".
    pub fn header(&self, name: &str) -> Option<String> {
        let values: Vec<&str> = self
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect();
        (!values.is_empty()).then(|| values.join(", "))
    }

    /// `response.ok`
    pub fn ok(&self) -> bool {
        self.status < 400
    }

    pub fn status_error(&self, url: &str) -> NetError {
        NetError {
            connect: false,
            message: status_error(self.status, url),
        }
    }

    /// The next piece of the (decoded) body, at most `max` bytes; empty at the end.
    pub fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        loop {
            match self.body.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_error(e)),
            }
        }
    }
}

/// `raise_for_status()`'s message, for a status that is not ok.
pub fn status_error(status: u16, url: &str) -> String {
    let kind = if status < 500 {
        "Client Error"
    } else {
        "Server Error"
    };
    format!("{status} {kind}: {} for url: {url}", reason(status))
}

fn reason(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        410 => "Gone",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

fn io_error(e: std::io::Error) -> NetError {
    NetError {
        connect: false,
        message: e.to_string(),
    }
}

/// An agent for one `host:port` SOCKS5 endpoint (`None`: direct, for tests and the
/// external list), with separate connect and read budgets.
pub fn agent(proxy: Option<&str>, timeout: (Duration, Duration)) -> Result<ureq::Agent, NetError> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(timeout.0)
        .timeout_read(timeout.1)
        .timeout_write(timeout.1)
        .redirects(MAX_REDIRECTS)
        .tls_config(TLS.clone());
    if let Some(proxy) = proxy {
        // ureq spells remote resolution "socks5": it always hands the hostname over.
        let p = ureq::Proxy::new(format!("socks5://{proxy}")).map_err(|e| NetError {
            connect: true,
            message: format!("bad proxy {proxy}: {e}"),
        })?;
        builder = builder.proxy(p);
    }
    Ok(builder.build())
}

/// Send one request. Any status comes back as a [`Response`]; only a request that got
/// no answer is an `Err`.
pub fn send(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    user_agent: Option<&str>,
    extra: &[(&str, &str)],
) -> Result<Response, NetError> {
    let mut req = agent
        .request(method, url)
        .set("User-Agent", user_agent.unwrap_or(DEFAULT_USER_AGENT))
        .set("Accept-Encoding", ACCEPT_ENCODING)
        .set("Accept", "*/*")
        .set("Connection", "keep-alive");
    for (k, v) in extra {
        req = req.set(k, v);
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(t)) => return Err(transport_error(&t)),
    };
    let status = resp.status();
    let headers: Vec<(String, String)> = resp
        .headers_names()
        .into_iter()
        .flat_map(|name| {
            resp.all(&name)
                .into_iter()
                .map(|v| (name.to_ascii_lowercase(), v.to_string()))
                .collect::<Vec<_>>()
        })
        .collect();
    let encoding = resp.header("content-encoding").unwrap_or("").to_string();
    let raw: Box<dyn Read + Send> = Box::new(resp.into_reader());
    let body = if method == "HEAD" {
        raw
    } else {
        decoded(raw, &encoding).map_err(io_error)?
    };
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// `requests.utils.default_user_agent()`, for a call that sets none (the external list).
pub const DEFAULT_USER_AGENT: &str = "python-requests/2.32.5";

fn transport_error(t: &ureq::Transport) -> NetError {
    NetError {
        connect: rvtree::transport::http::refused(t),
        message: t.to_string(),
    }
}

/// urllib3's `_get_decoder`: every listed coding, undone in reverse order. Unknown
/// codings are passed through, as urllib3 passes them.
pub fn decoded(
    mut body: Box<dyn Read + Send>,
    encoding: &str,
) -> std::io::Result<Box<dyn Read + Send>> {
    let codings: Vec<String> = encoding
        .split(',')
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .collect();
    for coding in codings.iter().rev() {
        body = match coding.as_str() {
            "gzip" | "x-gzip" => Box::new(flate2::read::MultiGzDecoder::new(body)),
            "deflate" => deflate(body)?,
            "br" => Box::new(brotli_decompressor::Decompressor::new(body, 64 * 1024)),
            "zstd" => Box::new(ruzstd::StreamingDecoder::new(body).map_err(
                |e: ruzstd::frame_decoder::FrameDecoderError| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
                },
            )?),
            _ => body,
        };
    }
    Ok(body)
}

/// urllib3's `DeflateDecoder`: zlib-wrapped as the RFC says, or raw as servers send it.
fn deflate(body: Box<dyn Read + Send>) -> std::io::Result<Box<dyn Read + Send>> {
    let mut r = BufReader::new(body);
    let head = r.fill_buf()?;
    let zlib = head.len() >= 2
        && head[0] & 0x0f == 8
        && (u16::from(head[0]) << 8 | u16::from(head[1])) % 31 == 0;
    Ok(if zlib {
        Box::new(flate2::read::ZlibDecoder::new(r))
    } else {
        Box::new(flate2::read::DeflateDecoder::new(r))
    })
}

static TOR_REPLY_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)\b0x(f[0-7])\b").expect("tor reply pattern"));

/// `explain_error`: the error as text, with a tor ExtendedErrors reply named. The SOCKS
/// layer only knows "0xf0: Unknown error", which reads like a broken proxy when it means
/// the onion's descriptor is gone.
pub fn explain_error(text: &str) -> String {
    let Some(m) = TOR_REPLY_RE.captures(text) else {
        return text.to_string();
    };
    let code = u8::from_str_radix(&m[1], 16).unwrap_or(0);
    match TOR_SOCKS_REPLIES.iter().find(|(c, _)| *c == code) {
        Some((_, why)) => format!("{text} (tor: {why})"),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explain_error_names_an_onion_code() {
        assert_eq!(
            explain_error("Socket error: 0xf0: Unknown error"),
            "Socket error: 0xf0: Unknown error (tor: onion descriptor not found)"
        );
    }

    #[test]
    fn explain_error_leaves_other_errors_and_addresses_alone() {
        for text in [
            "Connection refused",
            "connect to 0x7f000001 failed",
            "0xf8: Unknown error",
            "port 0xf0f0",
        ] {
            assert_eq!(explain_error(text), text);
        }
    }

    #[test]
    fn every_coding_requests_advertises_is_undone() {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(b"hello").unwrap();
        let body: Box<dyn Read + Send> = Box::new(std::io::Cursor::new(gz.finish().unwrap()));
        let mut out = String::new();
        decoded(body, "gzip")
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "hello");

        for zlib in [true, false] {
            let data = if zlib {
                let mut e =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(b"deflated").unwrap();
                e.finish().unwrap()
            } else {
                let mut e =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(b"deflated").unwrap();
                e.finish().unwrap()
            };
            let mut out = String::new();
            decoded(Box::new(std::io::Cursor::new(data)), "Deflate")
                .unwrap()
                .read_to_string(&mut out)
                .unwrap();
            assert_eq!(out, "deflated", "zlib-wrapped: {zlib}");
        }
    }
}
