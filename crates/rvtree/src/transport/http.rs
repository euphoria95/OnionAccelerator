//! One Tor circuit: an HTTP agent pinned to a distinct SOCKS credential.
//!
//! Tor gives every distinct SOCKS username/password its own circuit (`IsolateSOCKSAuth`,
//! on by default), so handing each lane a different credential buys real parallel
//! bandwidth. The agent is long-lived because a fresh handshake through Tor costs seconds.
//!
//! TLS certificates are **not** verified by default. An onion address is itself the
//! service's public key, so the address already authenticates the peer end to end, and
//! onion services almost never carry a certificate a CA would vouch for. `--verify-tls`
//! restores the check for clearnet hosts reached through an untrusted exit.

use crate::error::{Error, Result};
use crate::util::token_hex;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Response headers with lowercased names. Repeated headers are joined with ", ", which
/// is what `requests` hands back.
pub type Headers = BTreeMap<String, String>;

pub const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; rv:128.0) Gecko/20100101 Firefox/128.0";

/// How many redirects one GET may follow, as `requests.Session.max_redirects` was set.
const MAX_REDIRECTS: usize = 5;

/// `True`/`False`, or a CA bundle to verify against.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Verify {
    #[default]
    Off,
    On,
    CaBundle(PathBuf),
}

impl Verify {
    pub fn enabled(&self) -> bool {
        !matches!(self, Verify::Off)
    }
}

/// An HTTP response whose body has not been read yet.
pub struct Response {
    pub status: u16,
    pub headers: Headers,
    /// Bytes already pulled off the body, e.g. by gate detection, that a reader must see
    /// before anything still on the wire.
    prefix: Vec<u8>,
    reader: Box<dyn Read + Send + Sync>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// Read up to `max` bytes of the body, keeping them for whoever reads it next.
    pub fn peek(&mut self, max: usize) -> std::io::Result<&[u8]> {
        let mut chunk = [0u8; 16 * 1024];
        while self.prefix.len() < max {
            let n = self.reader.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            self.prefix.extend_from_slice(&chunk[..n]);
        }
        Ok(&self.prefix)
    }

    /// Read the next piece of the body into `buf`, prefix first.
    pub fn read_chunk(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.prefix.is_empty() {
            let n = buf.len().min(self.prefix.len());
            buf[..n].copy_from_slice(&self.prefix[..n]);
            self.prefix.drain(..n);
            return Ok(n);
        }
        self.reader.read(buf)
    }
}

/// What went wrong with one request, sorted the way the retry logic needs.
pub enum RequestError {
    Tls(String),
    /// Nothing answered: the proxy refused, could not reach the site, or the connection
    /// was closed before a response. What `requests` calls a `ConnectionError`.
    Connect(String),
    /// Something else: a read timeout, too many redirects, a malformed reply.
    Other(String),
}

impl RequestError {
    pub fn message(&self) -> &str {
        match self {
            RequestError::Tls(m) | RequestError::Connect(m) | RequestError::Other(m) => m,
        }
    }

    /// The CLI-facing error, worded as `_request_error` words it.
    pub fn into_error(self, url: &str, verify: &Verify) -> Error {
        match self {
            RequestError::Tls(m) if verify.enabled() => Error::Tls(format!(
                "TLS verification failed for {url}: {m}\nrvtree does not verify certificates \
                 by default — drop --verify-tls, or point --ca-bundle at the issuing CA."
            )),
            RequestError::Tls(m) => Error::Tls(format!("TLS handshake failed for {url}: {m}")),
            RequestError::Connect(m) | RequestError::Other(m) => {
                Error::Transport(format!("could not reach {url}: {m}"))
            }
        }
    }
}

/// Reject proxy schemes that would resolve the target hostname locally.
///
/// `socks5://` makes the client do DNS itself, which leaks the target to the local
/// resolver and cannot reach `.onion` names at all. Only `socks5h://` (and the
/// equivalent `socks4a`) defer resolution to the proxy.
pub fn check_proxy(proxy: Option<&str>) -> Result<Option<String>> {
    let Some(proxy) = proxy else { return Ok(None) };
    if matches!(proxy, "" | "none" | "direct") {
        return Ok(None);
    }
    let scheme = crate::util::url_scheme(proxy);
    if scheme == "socks5" || scheme == "socks4" {
        return Err(Error::transport(format!(
            "refusing proxy scheme '{scheme}': it resolves DNS locally, which leaks the target \
             host and cannot reach .onion addresses. Use socks5h:// instead."
        )));
    }
    if !matches!(scheme.as_str(), "socks5h" | "socks4a" | "http" | "https") {
        return Err(Error::transport(format!(
            "unsupported proxy scheme '{scheme}'"
        )));
    }
    Ok(Some(proxy.to_string()))
}

/// Split a proxy URL into (scheme, host, port), keeping IPv6 brackets.
fn proxy_parts(proxy: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = proxy.split_once("://")?;
    let rest = rest.split('/').next().unwrap_or("");
    let rest = rest.rsplit('@').next().unwrap_or(rest);
    let (host, port) = rest.rsplit_once(':')?;
    Some((
        scheme.to_ascii_lowercase(),
        host.to_string(),
        port.to_string(),
    ))
}

#[derive(Debug)]
struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// `--ca-bundle` verification. WebPKI refuses a CA certificate presented as the server's
/// own (`CaUsedAsEndEntity`), which is exactly what pinning a self-signed onion service
/// looks like; OpenSSL, and so the reference, accepts it. A certificate that is itself in
/// the bundle is therefore trusted outright once its name matches. Everything else goes
/// through the WebPKI verifier, and handshake signatures are always checked.
#[derive(Debug)]
struct BundleVerifier {
    webpki: Arc<rustls::client::WebPkiServerVerifier>,
    pinned: Vec<rustls::pki_types::CertificateDer<'static>>,
}

impl rustls::client::danger::ServerCertVerifier for BundleVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if self
            .pinned
            .iter()
            .any(|c| c.as_ref() == end_entity.as_ref())
        {
            let parsed = rustls::server::ParsedCertificate::try_from(end_entity)?;
            rustls::client::verify_server_name(&parsed, server_name)?;
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }
        self.webpki
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

/// The TLS policy every circuit of a transport shares.
pub fn tls_config(verify: &Verify) -> Result<Arc<rustls::ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::transport(format!("TLS setup failed: {e}")))?;
    let config = match verify {
        Verify::Off => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
            .with_no_client_auth(),
        Verify::On => {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            builder.with_root_certificates(roots).with_no_client_auth()
        }
        Verify::CaBundle(path) => {
            let pem = std::fs::read(path).map_err(|e| {
                Error::transport(format!("could not read CA bundle {}: {e}", path.display()))
            })?;
            let bad = |e: &dyn std::fmt::Display| {
                Error::transport(format!("bad CA bundle {}: {e}", path.display()))
            };
            let mut roots = rustls::RootCertStore::empty();
            let mut pinned = Vec::new();
            for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
                let cert = cert.map_err(|e| bad(&e))?;
                roots.add(cert.clone()).map_err(|e| bad(&e))?;
                pinned.push(cert);
            }
            if roots.is_empty() {
                return Err(Error::transport(format!(
                    "no certificates in CA bundle {}",
                    path.display()
                )));
            }
            let webpki = rustls::client::WebPkiServerVerifier::builder_with_provider(
                Arc::new(roots),
                provider.clone(),
            )
            .build()
            .map_err(|e| bad(&e))?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(BundleVerifier { webpki, pinned }))
                .with_no_client_auth()
        }
    };
    Ok(Arc::new(config))
}

/// One circuit's HTTP agent. Rebuilt with a brand-new credential by [`Circuit::rotate`].
pub struct Circuit {
    pub index: usize,
    proxy: Option<String>,
    pub user_agent: String,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    tls: Arc<rustls::ClientConfig>,
    /// The SOCKS username this circuit presents, before the random half of the credential.
    label: String,
    agent: ureq::Agent,
    /// The SOCKS username this circuit currently presents, for tests and diagnostics.
    pub credential: Option<String>,
    /// `scheme://user:password@host:port`: whoever dials this rides the same circuit.
    pub isolated_proxy: Option<String>,
}

impl Circuit {
    pub fn new(
        index: usize,
        proxy: Option<String>,
        user_agent: String,
        timeout: (Duration, Duration),
        tls: Arc<rustls::ClientConfig>,
    ) -> Result<Circuit> {
        Circuit::with_label("rv", index, proxy, user_agent, timeout, tls)
    }

    /// [`Circuit::new`] with the SOCKS username's prefix chosen by the caller (`rv` for
    /// rvtree, `oa` for the crawler), so a log line at the daemon reads against the caller's
    /// own lane numbers. The index follows the prefix and the password stays random.
    pub fn with_label(
        label: &str,
        index: usize,
        proxy: Option<String>,
        user_agent: String,
        timeout: (Duration, Duration),
        tls: Arc<rustls::ClientConfig>,
    ) -> Result<Circuit> {
        let (agent, credential, isolated_proxy) =
            build_agent(label, index, proxy.as_deref(), timeout, &tls)?;
        Ok(Circuit {
            index,
            proxy,
            user_agent,
            connect_timeout: timeout.0,
            read_timeout: timeout.1,
            tls,
            label: label.to_string(),
            agent,
            credential,
            isolated_proxy,
        })
    }

    /// The same lane on a brand-new circuit, e.g. after a dead exit node. `None` if one
    /// cannot be built, in which case the old one is as good as anything.
    pub fn fresh(&self) -> Option<Circuit> {
        Circuit::with_label(
            &self.label,
            self.index,
            self.proxy.clone(),
            self.user_agent.clone(),
            (self.connect_timeout, self.read_timeout),
            self.tls.clone(),
        )
        .ok()
    }

    /// GET `url`, following up to five redirects, with nothing of the body read.
    ///
    /// `deadline` bounds the exchange as a whole, on top of the per-read timeout, which is how
    /// a hedge copy that has already lost is kept from parking its lane for long.
    pub fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        deadline: Option<Duration>,
    ) -> std::result::Result<Response, RequestError> {
        let mut current = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let resp = self.send("GET", &current, headers, deadline, None)?;
            if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                if let Some(location) = resp.header("location") {
                    current = join_url(&current, location)
                        .map_err(|e| RequestError::Other(format!("bad redirect: {e}")))?;
                    continue;
                }
            }
            return Ok(resp);
        }
        Err(RequestError::Other(format!(
            "Exceeded {MAX_REDIRECTS} redirects."
        )))
    }

    /// POST a form, without following the redirect that answers it.
    pub fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
    ) -> std::result::Result<Response, RequestError> {
        self.send("POST", url, &[], None, Some(form))
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        deadline: Option<Duration>,
        form: Option<&[(&str, &str)]>,
    ) -> std::result::Result<Response, RequestError> {
        let mut req = self
            .agent
            .request(method, url)
            .set("User-Agent", &self.user_agent)
            .set("Accept", "*/*")
            .set("Accept-Encoding", "identity");
        for (k, v) in headers {
            req = req.set(k, v);
        }
        if let Some(d) = deadline {
            req = req.timeout(d);
        }
        let result = match form {
            Some(form) => req.send_form(form),
            None => req.call(),
        };
        let resp = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(ureq::Error::Transport(t)) => return Err(classify(&t)),
        };
        let mut out = Headers::new();
        for name in resp.headers_names() {
            let values = resp.all(&name);
            out.insert(name.to_ascii_lowercase(), values.join(", "));
        }
        Ok(Response {
            status: resp.status(),
            headers: out,
            prefix: Vec::new(),
            reader: resp.into_reader(),
        })
    }
}

/// One request as a caller spells it: any method, the caller's own headers, an optional
/// body. Nothing is added beyond the circuit's User-Agent, and no redirect is followed.
pub struct Outgoing<'a> {
    pub method: &'a str,
    pub url: &'a str,
    /// Sent in this order. A header named here replaces the circuit's own User-Agent.
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a [u8]>,
    /// Bounds the whole exchange, the body included. Connect and read timeouts still apply
    /// on top of it, as they were set on the circuit.
    pub deadline: Option<Duration>,
}

/// A response whose head has arrived and whose body has not been read.
pub struct Reply {
    pub status: u16,
    /// Lowercased names in the order first seen, each with every value it was sent with.
    fields: Vec<(String, Vec<String>)>,
    reader: Box<dyn Read + Send + Sync>,
}

impl Reply {
    /// The first value of `name`, as a header lookup returns it.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.header_values(name).into_iter().next()
    }

    /// Every value `name` was sent with, in order.
    pub fn header_values(&self, name: &str) -> Vec<&str> {
        let name = name.to_ascii_lowercase();
        self.fields
            .iter()
            .filter(|(n, _)| *n == name)
            .flat_map(|(_, values)| values.iter().map(String::as_str))
            .collect()
    }

    /// Each name once, with its first value.
    pub fn fields(&self) -> Vec<(&str, &str)> {
        self.fields
            .iter()
            .filter_map(|(n, values)| values.first().map(|v| (n.as_str(), v.as_str())))
            .collect()
    }

    /// The body as it arrives on the wire: no content-coding is undone here.
    pub fn body(&mut self) -> &mut (dyn Read + Send + Sync) {
        self.reader.as_mut()
    }
}

/// How an exchange failed before a response head arrived, sorted the way a caller's retry
/// and liveness rules need. Failures in the body are the reader's own `io::Error`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The SOCKS daemon refused the connect, or could not be reached. `reply` is the
    /// reply byte when the daemon sent one; tor's ExtendedErrors are 0xF0-0xF7.
    Socks { reply: Option<u8>, message: String },
    /// The host could not be connected to: refused, unreachable, or without an address.
    Connect(String),
    /// A connect or read timeout, or the overall deadline, ran out.
    Timeout(String),
    /// The server closed the connection before it answered.
    Disconnected(String),
    /// The connection was reset before it answered.
    Reset(String),
    /// The URL cannot be requested at all.
    InvalidUrl(String),
    /// Anything else: a malformed reply, an unknown failure.
    Other(String),
}

impl Failure {
    pub fn message(&self) -> &str {
        match self {
            Failure::Socks { message, .. }
            | Failure::Connect(message)
            | Failure::Timeout(message)
            | Failure::Disconnected(message)
            | Failure::Reset(message)
            | Failure::InvalidUrl(message)
            | Failure::Other(message) => message,
        }
    }
}

impl Circuit {
    /// Send one request over this circuit and read its head. The body is left to the caller.
    pub fn exchange(&self, out: &Outgoing<'_>) -> std::result::Result<Reply, Failure> {
        let mut req = self
            .agent
            .request(out.method, out.url)
            .set("User-Agent", &self.user_agent);
        for (k, v) in out.headers {
            req = req.set(k, v);
        }
        if let Some(d) = out.deadline {
            req = req.timeout(d);
        }
        let result = match out.body {
            Some(body) => req.send_bytes(body),
            None => req.call(),
        };
        let resp = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(ureq::Error::Transport(t)) => return Err(self.classify_failure(&t)),
        };
        let mut fields: Vec<(String, Vec<String>)> = Vec::new();
        for name in resp.headers_names() {
            if fields.iter().any(|(n, _)| *n == name) {
                continue;
            }
            let decode = if name.eq_ignore_ascii_case("location") {
                escape_bytes
            } else {
                |raw: &[u8]| String::from_utf8_lossy(raw).into_owned()
            };
            let values = resp.all_raw(&name).into_iter().map(decode).collect();
            fields.push((name, values));
        }
        Ok(Reply {
            status: resp.status(),
            fields,
            reader: resp.into_reader(),
        })
    }

    fn classify_failure(&self, t: &ureq::Transport) -> Failure {
        use ureq::ErrorKind as K;
        let text = t.to_string();
        if timed_out(t) {
            return Failure::Timeout(text);
        }
        match t.kind() {
            K::InvalidUrl | K::UnknownScheme => Failure::InvalidUrl(text),
            K::ConnectionFailed | K::ProxyConnect | K::ProxyUnauthorized
                if self.proxy.is_some() =>
            {
                let words = io_error(t).map_or_else(|| text.clone(), ToString::to_string);
                Failure::Socks {
                    reply: socks_reply(&words),
                    message: words,
                }
            }
            K::ConnectionFailed | K::Dns => Failure::Connect(text),
            K::Io => match io_error(t).map(std::io::Error::kind) {
                Some(std::io::ErrorKind::ConnectionAborted) => Failure::Disconnected(text),
                Some(std::io::ErrorKind::ConnectionReset) => Failure::Reset(text),
                _ => Failure::Other(text),
            },
            _ => Failure::Other(text),
        }
    }
}

/// A redirect target with every byte that is not ASCII percent-encoded, which is what the
/// server meant by it whatever its charset.
fn escape_bytes(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if b.is_ascii() {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The innermost `io::Error` of a transport error, which is where the socket and the SOCKS
/// crate put their own words.
fn io_error(t: &ureq::Transport) -> Option<&std::io::Error> {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(t);
    let mut found = None;
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            found = Some(io);
        }
        source = err.source();
    }
    found
}

/// The reply byte from a SOCKS refusal worded `0xNN: Unknown error` by the vendored socks
/// crate (see vendor/socks/PATCHED.md).
fn socks_reply(words: &str) -> Option<u8> {
    let rest = words
        .strip_prefix("0x")
        .or_else(|| words.find("0x").map(|i| &words[i + 2..]))?;
    let hex = rest.get(..2)?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) || !rest[2..].starts_with(':') {
        return None;
    }
    u8::from_str_radix(hex, 16).ok()
}

fn build_agent(
    label: &str,
    index: usize,
    proxy: Option<&str>,
    timeout: (Duration, Duration),
    tls: &Arc<rustls::ClientConfig>,
) -> Result<(ureq::Agent, Option<String>, Option<String>)> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(timeout.0)
        .timeout_read(timeout.1)
        .timeout_write(timeout.1)
        .redirects(0)
        .max_idle_connections_per_host(2)
        .tls_config(tls.clone());
    let (mut credential, mut isolated) = (None, None);
    if let Some(proxy) = proxy {
        let (scheme, host, port) = proxy_parts(proxy)
            .ok_or_else(|| Error::transport(format!("unparseable proxy URL '{proxy}'")))?;
        // ureq spells remote resolution "socks5" (it always hands the hostname to the
        // proxy); the user-facing spelling stays socks5h so the refusal above means
        // something.
        let scheme = match scheme.as_str() {
            "socks5h" => "socks5",
            other => other,
        };
        // A distinct credential is what earns a distinct circuit.
        let user = format!("{label}{index}");
        let url = format!("{scheme}://{user}:{}@{host}:{port}", token_hex(8));
        let proxy = ureq::Proxy::new(&url)
            .map_err(|e| Error::transport(format!("bad proxy {proxy}: {e}")))?;
        builder = builder.proxy(proxy);
        credential = Some(user);
        isolated = Some(url);
    }
    Ok((builder.build(), credential, isolated))
}

fn classify(t: &ureq::Transport) -> RequestError {
    let text = t.to_string();
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(t);
    while let Some(err) = source {
        if err.downcast_ref::<rustls::Error>().is_some() {
            return RequestError::Tls(text);
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if io
                .get_ref()
                .is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some())
            {
                return RequestError::Tls(text);
            }
        }
        source = err.source();
    }
    if refused(t) {
        RequestError::Connect(text)
    } else {
        RequestError::Other(text)
    }
}

/// Did the request fail without anything having answered it?
pub fn refused(t: &ureq::Transport) -> bool {
    use ureq::ErrorKind::*;
    match t.kind() {
        Dns | ConnectionFailed | ProxyConnect | ProxyUnauthorized | InvalidProxyUrl => true,
        Io => !timed_out(t),
        _ => false,
    }
}

fn timed_out(t: &ureq::Transport) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(t);
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                return true;
            }
        }
        source = err.source();
    }
    t.to_string().contains("timed out")
}

/// `urllib.parse.urljoin`.
pub fn join_url(base: &str, reference: &str) -> std::result::Result<String, String> {
    let base = url::Url::parse(base).map_err(|e| e.to_string())?;
    base.join(reference)
        .map(|u| u.to_string())
        .map_err(|e| e.to_string())
}
