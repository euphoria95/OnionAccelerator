//! `urllib.parse` (and `posixpath.normpath`), behaviour for behaviour.
//!
//! The crawler's URL identity rules and the event stream's query parsing are written in
//! terms of these functions, so the port reproduces them rather than mapping them onto
//! the `url` crate. That crate implements the WHATWG URL standard, which a browser
//! follows and `urllib` does not: it would percent-encode, case-fold and resolve where
//! the reference keeps the text as given, and two runs would disagree about which URLs
//! are the same directory. Source of truth: CPython 3.14 `Lib/urllib/parse.py`.
//!
//! Not reproduced: the NFKC netloc check (`_checknetloc`), which only ever raises.

use std::fmt;

/// `ValueError` out of `urlsplit` and friends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlError(pub String);

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UrlError {}

pub type Result<T> = std::result::Result<T, UrlError>;

const USES_RELATIVE: &[&str] = &[
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms",
    "prospero", "rtsp", "rtsps", "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss",
];
const USES_NETLOC: &[&str] = &[
    "",
    "ftp",
    "http",
    "gopher",
    "nntp",
    "telnet",
    "imap",
    "wais",
    "file",
    "mms",
    "https",
    "shttp",
    "snews",
    "prospero",
    "rtsp",
    "rtsps",
    "rtspu",
    "rsync",
    "svn",
    "svn+ssh",
    "sftp",
    "nfs",
    "git",
    "git+ssh",
    "ws",
    "wss",
    "itms-services",
];
const USES_PARAMS: &[&str] = &[
    "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu",
    "sip", "sips", "mms", "sftp", "tel",
];

fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

fn is_c0_or_space(c: char) -> bool {
    c <= ' '
}

/// `urlsplit`'s five fields. Missing parts are empty, as in `SplitResult`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplitResult {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

/// `_urlsplit`: the same fields, with "absent" kept apart from "empty".
#[derive(Debug, Clone, Default)]
struct Parts {
    scheme: Option<String>,
    netloc: Option<String>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

fn split_netloc(url: &str, start: usize) -> (String, String) {
    let delim = url[start..]
        .find(['/', '?', '#'])
        .map(|i| i + start)
        .unwrap_or(url.len());
    (url[start..delim].to_string(), url[delim..].to_string())
}

fn check_bracketed_host(hostname: &str) -> Result<()> {
    if let Some(rest) = hostname.strip_prefix('v') {
        // \Av[a-fA-F0-9]+\..+\z
        let hex = rest
            .find(|c: char| !c.is_ascii_hexdigit())
            .unwrap_or(rest.len());
        let ok = hex > 0 && rest[hex..].starts_with('.') && rest.len() > hex + 1;
        if !ok {
            return Err(UrlError("IPvFuture address is invalid".into()));
        }
        return Ok(());
    }
    match parse_ip(hostname) {
        Some(std::net::IpAddr::V6(_)) => Ok(()),
        Some(std::net::IpAddr::V4(_)) => {
            Err(UrlError("An IPv4 address cannot be in brackets".into()))
        }
        None => Err(UrlError(format!(
            "'{hostname}' does not appear to be an IPv4 or IPv6 address"
        ))),
    }
}

/// `ipaddress.ip_address`, including an IPv6 scope id (`fe80::1%eth0`).
pub fn parse_ip(text: &str) -> Option<std::net::IpAddr> {
    if let Ok(v4) = text.parse::<std::net::Ipv4Addr>() {
        return Some(v4.into());
    }
    let (addr, zone) = match text.split_once('%') {
        Some((a, z)) => (a, Some(z)),
        None => (text, None),
    };
    if zone.is_some_and(|z| z.is_empty() || z.contains('%')) {
        return None;
    }
    addr.parse::<std::net::Ipv6Addr>().ok().map(Into::into)
}

fn check_bracketed_netloc(netloc: &str) -> Result<()> {
    let host_and_port = rpartition(netloc, "@").2;
    let (before, have_open, bracketed) = partition(host_and_port, "[");
    let hostname = if have_open {
        if !before.is_empty() {
            return Err(UrlError("Invalid IPv6 URL".into()));
        }
        let (hostname, _, port) = partition(bracketed, "]");
        if !port.is_empty() && !port.starts_with(':') {
            return Err(UrlError("Invalid IPv6 URL".into()));
        }
        hostname
    } else {
        partition(host_and_port, ":").0
    };
    check_bracketed_host(hostname)
}

fn urlsplit_parts(url: &str, allow_fragments: bool) -> Result<Parts> {
    let mut url: String = url.trim_start_matches(is_c0_or_space).to_string();
    url.retain(|c| !matches!(c, '\t' | '\r' | '\n'));
    let mut parts = Parts::default();
    if let Some(i) = url.find(':') {
        let first = url.chars().next().unwrap_or(' ');
        if i > 0 && first.is_ascii_alphabetic() && url[..i].chars().all(is_scheme_char) {
            parts.scheme = Some(url[..i].to_ascii_lowercase());
            url = url[i + 1..].to_string();
        }
    }
    if url.starts_with("//") {
        let (netloc, rest) = split_netloc(&url, 2);
        let (open, close) = (netloc.contains('['), netloc.contains(']'));
        if open != close {
            return Err(UrlError("Invalid IPv6 URL".into()));
        }
        if open && close {
            check_bracketed_netloc(&netloc)?;
        }
        parts.netloc = Some(netloc);
        url = rest;
    }
    if allow_fragments {
        if let Some((u, f)) = url.split_once('#') {
            parts.fragment = Some(f.to_string());
            url = u.to_string();
        }
    }
    if let Some((u, q)) = url.split_once('?') {
        parts.query = Some(q.to_string());
        url = u.to_string();
    }
    parts.path = url;
    Ok(parts)
}

/// `urllib.parse.urlsplit(url)`.
pub fn urlsplit(url: &str) -> Result<SplitResult> {
    let p = urlsplit_parts(url, true)?;
    Ok(SplitResult {
        scheme: p.scheme.unwrap_or_default(),
        netloc: p.netloc.unwrap_or_default(),
        path: p.path,
        query: p.query.unwrap_or_default(),
        fragment: p.fragment.unwrap_or_default(),
    })
}

/// `urlparse(url)`'s path and params: the path stops at a `;` in its last segment.
pub fn urlparse_path(url: &str) -> Result<(SplitResult, String)> {
    let mut split = urlsplit(url)?;
    let mut params = String::new();
    if USES_PARAMS.contains(&split.scheme.as_str()) && split.path.contains(';') {
        let path = split.path.clone();
        let cut = match path.rfind('/') {
            Some(slash) => path[slash..].find(';').map(|i| i + slash),
            None => path.find(';'),
        };
        if let Some(i) = cut {
            params = path[i + 1..].to_string();
            split.path = path[..i].to_string();
        }
    }
    Ok((split, params))
}

impl SplitResult {
    fn userinfo_hostinfo(&self) -> (Option<&str>, &str) {
        let (userinfo, have, hostinfo) = rpartition(&self.netloc, "@");
        (if have { Some(userinfo) } else { None }, hostinfo)
    }

    fn hostinfo(&self) -> (&str, Option<&str>) {
        let hostinfo = self.userinfo_hostinfo().1;
        let (_, have_open, bracketed) = partition(hostinfo, "[");
        let (hostname, port) = if have_open {
            let (hostname, _, port) = partition(bracketed, "]");
            (hostname, partition(port, ":").2)
        } else {
            let (hostname, _, port) = partition(hostinfo, ":");
            (hostname, port)
        };
        (hostname, if port.is_empty() { None } else { Some(port) })
    }

    /// `.hostname`: lowercased, brackets dropped, an IPv6 zone kept as written.
    pub fn hostname(&self) -> Option<String> {
        let host = self.hostinfo().0;
        if host.is_empty() {
            return None;
        }
        let (name, pct, zone) = partition(host, "%");
        Some(format!(
            "{}{}{}",
            name.to_lowercase(),
            if pct { "%" } else { "" },
            zone
        ))
    }

    /// `.port`, which raises `ValueError` for a port that is not one.
    pub fn port(&self) -> Result<Option<u16>> {
        let Some(port) = self.hostinfo().1 else {
            return Ok(None);
        };
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(UrlError(format!(
                "Port could not be cast to integer value as '{port}'"
            )));
        }
        match port.parse::<u64>() {
            Ok(n) if n <= 65535 => Ok(Some(n as u16)),
            _ => Err(UrlError("Port out of range 0-65535".into())),
        }
    }

    pub fn username(&self) -> Option<&str> {
        self.userinfo_hostinfo().0.map(|u| partition(u, ":").0)
    }

    pub fn password(&self) -> Option<&str> {
        let userinfo = self.userinfo_hostinfo().0?;
        let (_, have, password) = partition(userinfo, ":");
        if have {
            Some(password)
        } else {
            None
        }
    }
}

fn urlunsplit_parts(
    scheme: Option<&str>,
    netloc: Option<&str>,
    url: &str,
    query: Option<&str>,
    fragment: Option<&str>,
) -> String {
    let mut url = url.to_string();
    if let Some(netloc) = netloc {
        if !url.is_empty() && !url.starts_with('/') {
            url = format!("/{url}");
        }
        url = format!("//{netloc}{url}");
    } else if url.starts_with("//") {
        url = format!("//{url}");
    }
    if let Some(s) = scheme.filter(|s| !s.is_empty()) {
        url = format!("{s}:{url}");
    }
    if let Some(q) = query {
        url = format!("{url}?{q}");
    }
    if let Some(f) = fragment {
        url = format!("{url}#{f}");
    }
    url
}

/// `urllib.parse.urlunsplit((scheme, netloc, path, query, fragment))`.
pub fn urlunsplit(scheme: &str, netloc: &str, path: &str, query: &str, fragment: &str) -> String {
    let netloc = if netloc.is_empty() {
        if !scheme.is_empty()
            && USES_NETLOC.contains(&scheme)
            && (path.is_empty() || path.starts_with('/'))
        {
            Some("")
        } else {
            None
        }
    } else {
        Some(netloc)
    };
    let opt = |s: &str| {
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    };
    urlunsplit_parts(
        opt(scheme).as_deref(),
        netloc,
        path,
        opt(query).as_deref(),
        opt(fragment).as_deref(),
    )
}

impl SplitResult {
    /// `urlunsplit(parts)`, i.e. `parts.geturl()`.
    pub fn geturl(&self) -> String {
        urlunsplit(
            &self.scheme,
            &self.netloc,
            &self.path,
            &self.query,
            &self.fragment,
        )
    }
}

/// `urllib.parse.urljoin(base, url)`.
pub fn urljoin(base: &str, url: &str) -> Result<String> {
    if base.is_empty() {
        return Ok(url.to_string());
    }
    if url.is_empty() {
        return Ok(base.to_string());
    }
    let b = urlsplit_parts(base, true)?;
    let u = urlsplit_parts(url, true)?;
    let bscheme = b.scheme.clone();
    let scheme = u.scheme.clone().or(bscheme.clone());
    let s = scheme.as_deref().unwrap_or("");
    if scheme != bscheme || (!s.is_empty() && !USES_RELATIVE.contains(&s)) {
        return Ok(url.to_string());
    }
    let mut netloc = u.netloc.clone();
    if s.is_empty() || USES_NETLOC.contains(&s) {
        if netloc.as_deref().is_some_and(|n| !n.is_empty()) {
            return Ok(urlunsplit_parts(
                scheme.as_deref(),
                netloc.as_deref(),
                &u.path,
                u.query.as_deref(),
                u.fragment.as_deref(),
            ));
        }
        netloc = b.netloc.clone();
    }
    let (mut query, mut fragment) = (u.query.clone(), u.fragment.clone());
    if u.path.is_empty() {
        if query.is_none() {
            query = b.query.clone();
            if fragment.is_none() {
                fragment = b.fragment.clone();
            }
        }
        return Ok(urlunsplit_parts(
            scheme.as_deref(),
            netloc.as_deref(),
            &b.path,
            query.as_deref(),
            fragment.as_deref(),
        ));
    }

    let mut base_parts: Vec<&str> = b.path.split('/').collect();
    if base_parts.last() != Some(&"") {
        base_parts.pop();
    }
    let segments: Vec<&str> = if u.path.starts_with('/') {
        u.path.split('/').collect()
    } else {
        let mut all = base_parts;
        all.extend(u.path.split('/'));
        // segments[1:-1] = filter(None, segments[1:-1])
        if all.len() > 2 {
            let last = all[all.len() - 1];
            let mut kept = vec![all[0]];
            kept.extend(all[1..all.len() - 1].iter().filter(|s| !s.is_empty()));
            kept.push(last);
            all = kept;
        }
        all
    };
    let mut resolved: Vec<&str> = Vec::new();
    for seg in &segments {
        match *seg {
            ".." => {
                resolved.pop();
            }
            "." => {}
            other => resolved.push(other),
        }
    }
    if matches!(segments.last(), Some(&".") | Some(&"..")) {
        resolved.push("");
    }
    let joined = resolved.join("/");
    Ok(urlunsplit_parts(
        scheme.as_deref(),
        netloc.as_deref(),
        if joined.is_empty() { "/" } else { &joined },
        query.as_deref(),
        fragment.as_deref(),
    ))
}

/// `urllib.parse.urldefrag(url)`: (url without its fragment, the fragment).
pub fn urldefrag(url: &str) -> Result<(String, String)> {
    if !url.contains('#') {
        return Ok((url.to_string(), String::new()));
    }
    let p = urlsplit_parts(url, true)?;
    let defrag = urlunsplit_parts(
        p.scheme.as_deref(),
        p.netloc.as_deref(),
        &p.path,
        p.query.as_deref(),
        None,
    );
    Ok((defrag, p.fragment.unwrap_or_default()))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `urllib.parse.unquote_to_bytes`.
pub fn unquote_to_bytes(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%' && i + 2 < s.len() {
            if let (Some(h), Some(l)) = (hex_val(s[i + 1]), hex_val(s[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// `bytes.decode('utf-8', 'replace')`.
pub fn decode_replace(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `urllib.parse.unquote(s)`: UTF-8, invalid sequences replaced.
///
/// Runs of ASCII are unquoted and decoded on their own; anything non-ASCII passes through
/// as written. That is how a `%C3` next to a literal `é` stays a replacement character.
pub fn unquote(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut run_start: Option<usize> = None;
    for (i, c) in s.char_indices() {
        if c.is_ascii() {
            run_start.get_or_insert(i);
        } else {
            if let Some(start) = run_start.take() {
                out.push_str(&decode_replace(&unquote_to_bytes(&s.as_bytes()[start..i])));
            }
            out.push(c);
        }
    }
    if let Some(start) = run_start {
        out.push_str(&decode_replace(&unquote_to_bytes(&s.as_bytes()[start..])));
    }
    out
}

/// `urllib.parse.unquote_plus(s)`.
pub fn unquote_plus(s: &str) -> String {
    unquote(&s.replace('+', " "))
}

fn always_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~')
}

/// `urllib.parse.quote_from_bytes(bs, safe)`.
pub fn quote_from_bytes(bs: &[u8], safe: &str) -> String {
    let safe: Vec<u8> = safe.bytes().filter(|b| *b < 128).collect();
    let mut out = String::with_capacity(bs.len());
    for &b in bs {
        if always_safe(b) || safe.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `urllib.parse.quote(s, safe)`. Python's default `safe` is `"/"`.
pub fn quote(s: &str, safe: &str) -> String {
    quote_from_bytes(s.as_bytes(), safe)
}

/// `urllib.parse.quote_plus(s, safe)`. Python's default `safe` is `""`.
pub fn quote_plus(s: &str, safe: &str) -> String {
    if !s.contains(' ') {
        return quote(s, safe);
    }
    quote(s, &format!("{safe} ")).replace(' ', "+")
}

/// `urllib.parse.parse_qsl(qs, keep_blank_values)`, separator `&`.
pub fn parse_qsl(qs: &str, keep_blank_values: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if qs.is_empty() {
        return out;
    }
    for name_value in qs.split('&') {
        if name_value.is_empty() {
            continue;
        }
        let (name, _, value) = partition(name_value, "=");
        if !value.is_empty() || keep_blank_values {
            out.push((unquote_plus(name), unquote_plus(value)));
        }
    }
    out
}

/// `urllib.parse.parse_qs(qs, keep_blank_values)`, in first-seen key order.
pub fn parse_qs(qs: &str, keep_blank_values: bool) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (name, value) in parse_qsl(qs, keep_blank_values) {
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some((_, values)) => values.push(value),
            None => out.push((name, vec![value])),
        }
    }
    out
}

/// `urllib.parse.urlencode(pairs)`: `quote_plus` on each side, safe `""`.
pub fn urlencode<K: AsRef<str>, V: AsRef<str>>(pairs: &[(K, V)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                quote_plus(k.as_ref(), ""),
                quote_plus(v.as_ref(), "")
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// `posixpath.normpath(path)`.
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial == 0 && comps.is_empty()) || comps.last() == Some(&"..") {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = format!("{}{}", "/".repeat(initial), comps.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// `str.partition(sep)`.
pub fn partition<'a>(s: &'a str, sep: &str) -> (&'a str, bool, &'a str) {
    match s.find(sep) {
        Some(i) => (&s[..i], true, &s[i + sep.len()..]),
        None => (s, false, ""),
    }
}

/// `str.rpartition(sep)`.
pub fn rpartition<'a>(s: &'a str, sep: &str) -> (&'a str, bool, &'a str) {
    match s.rfind(sep) {
        Some(i) => (&s[..i], true, &s[i + sep.len()..]),
        None => ("", false, s),
    }
}
