//! How big a remote file is, found without downloading it.

use crate::config::TRANSFER_TIMEOUT;
use crate::net::{self, Response};
use log::debug;

/// What a size probe learned about a URL. `size: None` means undetermined, which is not
/// the same as unreachable: `reachable` says whether any probe got an answer at all.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SizeProbe {
    pub size: Option<u64>,
    pub reachable: bool,
    pub source: String,
    pub error: Option<String>,
    /// Narrows an unreachable one: no connection could be made, which over Tor is as likely
    /// to be this proxy's fault as the site's, so it is worth asking another.
    pub refused: bool,
}

/// What the server said identifies this version of the file. The download engine sends one
/// back as `If-Range` on every piece.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl Validators {
    fn from(resp: &Response) -> Validators {
        let text = |name: &str| {
            let value = resp.header(name)?.trim().to_string();
            (!value.is_empty()).then_some(value)
        };
        Validators {
            etag: text("etag"),
            last_modified: text("last-modified"),
        }
    }
}

/// `_positive_int`: a header value as a positive int. Zero counts as undetermined: a
/// HEAD-hostile server answering "Content-Length: 0" is far more common than an empty file.
pub fn positive_int(value: Option<&str>) -> Option<u64> {
    let text = value?.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok().filter(|n| *n > 0)
}

/// `email.utils.unquote`
fn email_unquote(s: &str) -> String {
    if s.len() > 1 {
        if s.starts_with('"') && s.ends_with('"') {
            return s[1..s.len() - 1]
                .replace("\\\\", "\\")
                .replace("\\\"", "\"");
        }
        if s.starts_with('<') && s.ends_with('>') {
            return s[1..s.len() - 1].to_string();
        }
    }
    s.to_string()
}

/// `email.message._parseparam`: split on ';' outside quoted strings, keys lower-cased.
fn parse_params(value: &str) -> Vec<String> {
    let mut s = format!(";{value}");
    let mut out = Vec::new();
    while s.starts_with(';') {
        s.remove(0);
        let quotes_before =
            |end: usize, s: &str| s[..end].matches('"').count() - s[..end].matches("\\\"").count();
        let mut end = s.find(';').map(|e| e as isize).unwrap_or(-1);
        while end > 0 && quotes_before(end as usize, &s) % 2 == 1 {
            end = s[end as usize + 1..]
                .find(';')
                .map(|e| e as isize + end + 1)
                .unwrap_or(-1);
        }
        let end = if end < 0 { s.len() } else { end as usize };
        let mut f = s[..end].to_string();
        if let Some(i) = f.find('=') {
            f = format!("{}={}", f[..i].trim().to_lowercase(), f[i + 1..].trim());
        }
        out.push(f.trim().to_string());
        s = s[end..].to_string();
    }
    out
}

/// One RFC 2231 continuation: (section number, value, percent-encoded).
type Continuation = (Option<u32>, String, bool);

/// A decoded parameter: plain, or RFC 2231's (charset, language, value).
enum Param {
    Plain(String),
    Rfc2231(String),
}

/// `Message._get_params_preserve` + `email.utils.decode_params`, then `get_param`'s
/// unquote: the parameters in the order get_param searches them.
fn decoded_params(value: &str) -> Vec<(String, Param)> {
    let raw: Vec<(String, String)> = parse_params(value)
        .into_iter()
        .map(|p| match p.split_once('=') {
            Some((n, v)) => (n.trim().to_string(), v.trim().to_string()),
            None => (p.trim().to_string(), String::new()),
        })
        .collect();
    let Some((first, rest)) = raw.split_first() else {
        return Vec::new();
    };
    let mut params = vec![(first.0.clone(), Param::Plain(email_unquote(&first.1)))];
    let continuation = regex::Regex::new(r"^(\w+)\*(?:([0-9]+)\*?)?$").expect("rfc2231 pattern");
    // name -> [(num, value, encoded)], in first-seen order
    let mut rfc2231: Vec<(String, Vec<Continuation>)> = Vec::new();
    for (name, value) in rest {
        let encoded = name.ends_with('*');
        let value = email_unquote(value);
        if let Some(c) = continuation.captures(name) {
            let (base, num) = (
                c[1].to_string(),
                c.get(2).and_then(|n| n.as_str().parse().ok()),
            );
            match rfc2231.iter_mut().find(|(n, _)| *n == base) {
                Some((_, parts)) => parts.push((num, value, encoded)),
                None => rfc2231.push((base, vec![(num, value, encoded)])),
            }
        } else {
            params.push((name.clone(), Param::Plain(value)));
        }
    }
    for (name, mut parts) in rfc2231 {
        parts.sort_by(|a, b| (a.0, &a.1, a.2).cmp(&(b.0, &b.1, b.2)));
        let mut extended = false;
        let mut joined = String::new();
        for (_, s, encoded) in parts {
            if encoded {
                // urllib.parse.unquote(s, encoding="latin-1")
                let bytes: Vec<u8> = percent_encoding::percent_decode_str(&s).collect();
                joined.extend(bytes.iter().map(|&b| b as char));
                extended = true;
            } else {
                joined.push_str(&s);
            }
        }
        if extended {
            // decode_rfc2231: charset'language'value, or the whole thing if no ticks
            let pieces: Vec<&str> = joined.splitn(3, '\'').collect();
            let v = if pieces.len() <= 2 {
                joined.clone()
            } else {
                pieces[2].to_string()
            };
            params.push((name, Param::Rfc2231(v)));
        } else {
            params.push((name, Param::Plain(joined)));
        }
    }
    params
}

/// `_size_from_content_disposition`: the optional `size` parameter, read the way the
/// stdlib header parser reads it -- so `filename="report-size=99.pdf"` is not a size.
pub fn size_from_content_disposition(raw: Option<&str>) -> Option<u64> {
    let raw = raw.filter(|r| !r.is_empty())?;
    let param = decoded_params(raw)
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("size"))?
        .1;
    let value = match param {
        Param::Plain(v) | Param::Rfc2231(v) => v,
    };
    positive_int(Some(&value))
}

/// `_size_from_content_range`: the total after the slash. An unsatisfied range answers
/// `bytes */0`, which is rejected as undetermined.
pub fn size_from_content_range(raw: Option<&str>) -> Option<u64> {
    let raw = raw.unwrap_or("");
    positive_int(Some(raw.rsplit('/').next().unwrap_or("")))
}

/// `_size_from_response`: the size one response advertises, and which header said so.
///
/// A non-identity Content-Encoding disqualifies the whole response: its numbers describe
/// the compressed transfer, not the file. On a 206 the Content-Length is the length of
/// the range (one byte, for the probe), so the size comes from Content-Range instead.
pub fn size_from_response(
    status: u16,
    header: impl Fn(&str) -> Option<String>,
) -> (Option<u64>, &'static str) {
    let encoding = header("content-encoding")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if !encoding.is_empty() && encoding != "identity" {
        debug!("Ignoring the sizes on a response sent with Content-Encoding: {encoding}");
        return (None, "");
    }
    if status == 206 {
        if let Some(size) = size_from_content_range(header("content-range").as_deref()) {
            return (Some(size), "Content-Range");
        }
    } else if let Some(size) = positive_int(header("content-length").as_deref()) {
        return (Some(size), "Content-Length");
    }
    if let Some(size) = size_from_content_disposition(header("content-disposition").as_deref()) {
        return (Some(size), "Content-Disposition size=");
    }
    (None, "")
}

/// `probe_remote_size`: HEAD, then a one-byte range GET, then a plain GET aborted once
/// its headers are in, stopping at the first that names a size.
///
/// A connection error ends the ladder (the remaining probes would fail the same way on
/// the same proxy); any other failure, or a status >= 400, moves on to the next rung. No
/// body is ever read: dropping an unread response closes the connection, which is what
/// keeps the payload from being downloaded.
pub fn probe_remote_size(url: &str, proxy: Option<&str>, ua: Option<&str>) -> SizeProbe {
    probe_remote_size_within(url, proxy, ua, TRANSFER_TIMEOUT)
}

/// [`probe_remote_size`] with explicit (connect, read) budgets.
pub fn probe_remote_size_within(
    url: &str,
    proxy: Option<&str>,
    ua: Option<&str>,
    timeout: (std::time::Duration, std::time::Duration),
) -> SizeProbe {
    probe_remote_size_ex(url, proxy, ua, timeout).0
}

/// [`probe_remote_size_within`], plus the validators of the response that gave the size, so
/// that they describe the version whose length was measured.
pub fn probe_remote_size_ex(
    url: &str,
    proxy: Option<&str>,
    ua: Option<&str>,
    timeout: (std::time::Duration, std::time::Duration),
) -> (SizeProbe, Validators) {
    let none = Validators::default;
    let mut last_error: Option<String> = None;
    let mut reachable = false;
    let agent = match net::agent(proxy, timeout) {
        Ok(a) => a,
        Err(e) => {
            let probe = SizeProbe {
                error: Some(e.message),
                refused: true,
                ..SizeProbe::default()
            };
            return (probe, none());
        }
    };
    let proxy_label = proxy.unwrap_or("none");
    type Probe<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
    let probes: [Probe; 3] = [
        ("HEAD", "HEAD", &[]),
        ("range GET", "GET", &[("Range", "bytes=0-0")]),
        ("streamed GET", "GET", &[]),
    ];
    for (label, method, extra) in probes {
        let resp: Response = match net::send(&agent, method, url, ua, extra) {
            Ok(r) => r,
            Err(e) if e.connect => {
                debug!("{label} for {url} (proxy={proxy_label}) could not connect: {e}");
                let probe = SizeProbe {
                    reachable,
                    error: Some(e.message),
                    refused: !reachable,
                    ..SizeProbe::default()
                };
                return (probe, none());
            }
            Err(e) => {
                debug!("{label} for {url} (proxy={proxy_label}) failed: {e}");
                last_error = Some(e.message);
                continue;
            }
        };
        let status = resp.status;
        let joined = |name: &str| resp.header(name);
        let (size, source) = size_from_response(status, joined);
        let validators = Validators::from(&resp);
        drop(resp);
        if status >= 400 {
            last_error = Some(format!("HTTP {status}"));
            debug!("{label} for {url} returned HTTP {status}, trying the next probe");
            continue;
        }
        reachable = true;
        if let Some(size) = size {
            debug!("{url}: size={size} B via {source} ({label})");
            let probe = SizeProbe {
                size: Some(size),
                reachable: true,
                source: source.to_string(),
                ..SizeProbe::default()
            };
            return (probe, validators);
        }
    }
    debug!(
        "No size for {url} after all probes (last error: {})",
        last_error.as_deref().unwrap_or("None")
    );
    let probe = SizeProbe {
        reachable,
        error: last_error,
        ..SizeProbe::default()
    };
    (probe, none())
}

/// `get_remote_file_size`
pub fn get_remote_file_size(url: &str, proxy: Option<&str>, ua: Option<&str>) -> Option<u64> {
    probe_remote_size(url, proxy, ua).size
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_int_rejects_zero_and_junk() {
        assert_eq!(positive_int(Some(" 42 ")), Some(42));
        for bad in ["0", "", "-1", "1.5", "abc", "*"] {
            assert_eq!(positive_int(Some(bad)), None, "{bad}");
        }
        assert_eq!(positive_int(None), None);
    }

    #[test]
    fn content_disposition_reads_like_the_stdlib() {
        let cases: &[(&str, Option<u64>)] = &[
            ("attachment; size=1234", Some(1234)),
            ("attachment; filename=\"a.bin\"; size=\"99\"", Some(99)),
            ("attachment; filename=\"report-size=99.pdf\"", None),
            ("attachment; SIZE=7", Some(7)),
            ("attachment; size*=utf-8''4096", Some(4096)),
            ("attachment; size=0", None),
            ("attachment", None),
            ("attachment; filename=\"x;size=5\"", None),
        ];
        for (header, want) in cases {
            assert_eq!(
                size_from_content_disposition(Some(header)),
                *want,
                "{header}"
            );
        }
    }

    #[test]
    fn a_206_reads_content_range() {
        let h = |n: &str| match n {
            "content-range" => Some("bytes 0-0/1048576".to_string()),
            "content-length" => Some("1".to_string()),
            _ => None,
        };
        assert_eq!(
            size_from_response(206, h),
            (Some(1_048_576), "Content-Range")
        );
        assert_eq!(size_from_response(200, h), (Some(1), "Content-Length"));
    }

    #[test]
    fn an_encoded_response_has_no_usable_size() {
        let h = |n: &str| match n {
            "content-encoding" => Some("gzip".to_string()),
            "content-length" => Some("10".to_string()),
            _ => None,
        };
        assert_eq!(size_from_response(200, h), (None, ""));
    }
}
