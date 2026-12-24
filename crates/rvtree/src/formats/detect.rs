//! Working out what a remote URL is actually pointing at.
//!
//! Magic bytes come first and always win: a URL may end in `.bin`, be
//! content-negotiated, or lie outright. Names are consulted only when the bytes fail to
//! resolve, in the order Content-Disposition filename, Content-Type, URL path, with an
//! explicit override ahead of all of them.

use crate::error::Result;
use crate::fileio::ReadAt;
use crate::transport::Headers;
use crate::util::{basename, hb, hex_spaced, py_repr, unquote, url_path};
use log::{debug, info};

pub const ZIP: &str = "zip";
pub const SEVENZIP: &str = "7z";
pub const XZ: &str = "xz";
pub const TAR: &str = "tar";
pub const TAR_XZ: &str = "tar.xz";
pub const RAR: &str = "rar";
pub const UNKNOWN: &str = "unknown";

// Recognised but not supported, kept so the error message can be specific.
pub const GZIP: &str = "gzip";
pub const BZIP2: &str = "bzip2";
pub const ZSTD: &str = "zstd";
pub const TAR_GZ: &str = "tar.gz";
pub const TAR_BZ2: &str = "tar.bz2";
pub const TAR_ZST: &str = "tar.zst";

pub const SUPPORTED: [&str; 6] = [ZIP, SEVENZIP, TAR, XZ, TAR_XZ, RAR];

/// The compressors with no block index: nothing in them can be reached without
/// decompressing everything before it.
fn unindexed(fmt: &str) -> Option<&'static str> {
    match fmt {
        GZIP | TAR_GZ => Some("gzip"),
        BZIP2 | TAR_BZ2 => Some("bzip2"),
        ZSTD | TAR_ZST => Some("zstandard"),
        _ => None,
    }
}

fn tar_inside(fmt: &str) -> Option<&'static str> {
    match fmt {
        GZIP => Some(TAR_GZ),
        BZIP2 => Some(TAR_BZ2),
        ZSTD => Some(TAR_ZST),
        _ => None,
    }
}

const HEAD: u64 = 264; // far enough to reach the tar ustar magic at offset 257
const EOCD_SIG: &[u8] = b"PK\x05\x06";

// Longest first: `.tar.gz` must be matched before `.gz`.
const BY_SUFFIX: &[(&str, &str)] = &[
    (".tar.xz", TAR_XZ),
    (".tar.gz", TAR_GZ),
    (".tar.bz2", TAR_BZ2),
    (".tar.zst", TAR_ZST),
    (".txz", TAR_XZ),
    (".tgz", TAR_GZ),
    (".tbz2", TAR_BZ2),
    (".tbz", TAR_BZ2),
    (".tzst", TAR_ZST),
    (".tar", TAR),
    (".zip", ZIP),
    (".zipx", ZIP),
    (".jar", ZIP),
    (".7z", SEVENZIP),
    (".rar", RAR),
    (".cbr", RAR),
    (".r00", RAR),
    (".xz", XZ),
    (".gz", GZIP),
    (".bz2", BZIP2),
    (".zst", ZSTD),
];

fn by_mime(mime: &str) -> &'static str {
    match mime {
        "application/zip" | "application/x-zip-compressed" | "application/java-archive" => ZIP,
        "application/x-7z-compressed" => SEVENZIP,
        "application/x-rar-compressed" | "application/vnd.rar" | "application/x-rar" => RAR,
        "application/x-tar" | "application/tar" => TAR,
        "application/x-xz" | "application/xz" => XZ,
        "application/gzip" | "application/x-gzip" => GZIP,
        "application/x-bzip2" | "application/x-bzip" => BZIP2,
        "application/zstd" | "application/x-zstd" => ZSTD,
        _ => "",
    }
}

/// What the format is, and what convinced us of it.
#[derive(Debug, Clone)]
pub struct Detection {
    pub fmt: String,
    pub via: String,
    pub filename: String,
    pub head: Vec<u8>,
    pub content_type: String,
}

pub fn from_head(head: &[u8]) -> &'static str {
    let at = |a: usize, b: usize| head.get(a..b).unwrap_or(&[]);
    if [&b"PK\x03\x04"[..], b"PK\x05\x06", b"PK\x07\x08"].contains(&at(0, 4)) {
        return ZIP;
    }
    if at(0, 6) == b"7z\xbc\xaf\x27\x1c" {
        return SEVENZIP;
    }
    // RAR5 first: the two signatures agree up to the sixth byte.
    if at(0, 8) == b"Rar!\x1a\x07\x01\x00" || at(0, 7) == b"Rar!\x1a\x07\x00" {
        return RAR;
    }
    if at(0, 6) == b"\xfd7zXZ\x00" {
        return XZ;
    }
    if at(257, 263) == b"ustar\x00" || at(257, 263) == b"ustar " {
        return TAR;
    }
    if at(0, 2) == b"\x1f\x8b" {
        return GZIP;
    }
    if at(0, 3) == b"BZh" {
        return BZIP2;
    }
    if at(0, 4) == b"\x28\xb5\x2f\xfd" {
        return ZSTD;
    }
    ""
}

/// Self-extracting zips carry an executable stub, so the local header is not at 0. The
/// End of Central Directory record near the tail still identifies them.
pub fn has_eocd(fp: &dyn ReadAt) -> Result<bool> {
    let size = fp.size();
    if size < 22 {
        return Ok(false);
    }
    let window = size.min(65536 + 22);
    let tail = fp.pread(size - window, window)?;
    Ok(tail.windows(4).any(|w| w == EOCD_SIG))
}

/// Identify by content alone. Never consults any name.
pub fn detect(fp: &dyn ReadAt) -> Result<&'static str> {
    let magic = from_head(&fp.pread(0, HEAD)?);
    if !magic.is_empty() {
        return Ok(magic);
    }
    Ok(if has_eocd(fp)? { ZIP } else { UNKNOWN })
}

/// Map a filename to a format by its extension, or "" if it says nothing.
pub fn from_name(name: &str) -> &'static str {
    let lowered = name.trim().to_lowercase();
    BY_SUFFIX
        .iter()
        .find(|(suffix, _)| lowered.ends_with(suffix))
        .map(|(_, fmt)| *fmt)
        .unwrap_or("")
}

/// Map a Content-Type to a format, ignoring the ones that carry no information.
pub fn from_content_type(value: &str) -> &'static str {
    let mime = value.split(';').next().unwrap_or("").trim().to_lowercase();
    if mime.is_empty()
        || matches!(
            mime.as_str(),
            "application/octet-stream" | "binary/octet-stream" | "application/binary"
        )
    {
        return "";
    }
    by_mime(&mime)
}

fn header<'a>(headers: Option<&'a Headers>, name: &str) -> &'a str {
    headers
        .and_then(|h| {
            h.get(name).or_else(|| {
                h.iter()
                    .find(|(k, _)| k.to_lowercase() == name)
                    .map(|(_, v)| v)
            })
        })
        .map(String::as_str)
        .unwrap_or("")
}

/// The `filename` (or RFC 2231 `filename*`) parameter of a Content-Disposition value,
/// reduced to a basename, as `email.message.Message.get_filename` does.
pub fn filename_from_headers(headers: Option<&Headers>) -> String {
    let raw = header(headers, "content-disposition");
    if raw.is_empty() {
        return String::new();
    }
    let name = disposition_filename(raw).unwrap_or_default();
    basename(&name.replace('\\', "/")).trim().to_string()
}

/// Split header parameters on `;`, honouring quoted strings.
fn params(value: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut escape = false;
    for ch in value.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        match ch {
            '\\' if quoted => {
                cur.push(ch);
                escape = true;
            }
            '"' => {
                quoted = !quoted;
                cur.push(ch);
            }
            ';' if !quoted => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(ch),
        }
    }
    parts.push(cur);
    for part in parts.into_iter().skip(1) {
        if let Some((k, v)) = part.split_once('=') {
            let v = v.trim();
            let v = if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
                let inner = &v[1..v.len() - 1];
                let mut s = String::new();
                let mut esc = false;
                for c in inner.chars() {
                    if esc {
                        s.push(c);
                        esc = false;
                    } else if c == '\\' {
                        esc = true;
                    } else {
                        s.push(c);
                    }
                }
                s
            } else {
                v.to_string()
            };
            out.push((k.trim().to_lowercase(), v));
        }
    }
    out
}

fn disposition_filename(raw: &str) -> Option<String> {
    let ps = params(raw);
    // RFC 2231: filename*=charset'lang'percent-encoded, possibly split as filename*0*.
    let mut continued: Vec<(usize, bool, String)> = Vec::new();
    for (k, v) in &ps {
        if let Some(rest) = k.strip_prefix("filename*") {
            if rest.is_empty() {
                return Some(decode_2231(v, true));
            }
            let (num, encoded) = match rest.strip_suffix('*') {
                Some(n) => (n, true),
                None => (rest, false),
            };
            if let Ok(n) = num.parse::<usize>() {
                continued.push((n, encoded, v.clone()));
            }
        }
    }
    if !continued.is_empty() {
        continued.sort_by_key(|(n, _, _)| *n);
        let mut out = String::new();
        for (i, (_, encoded, v)) in continued.iter().enumerate() {
            if *encoded {
                out.push_str(&decode_2231(v, i == 0));
            } else {
                out.push_str(v);
            }
        }
        return Some(out);
    }
    ps.into_iter()
        .find(|(k, _)| k == "filename")
        .map(|(_, v)| v)
}

fn decode_2231(v: &str, with_charset: bool) -> String {
    let encoded = if with_charset {
        let mut it = v.splitn(3, '\'');
        match (it.next(), it.next(), it.next()) {
            (Some(_charset), Some(_lang), Some(rest)) => rest,
            _ => v,
        }
    } else {
        v
    };
    unquote(encoded)
}

/// The best name we have for the entity: what the server called it, else the URL's.
pub fn filename_for(url: &str, headers: Option<&Headers>) -> String {
    let from_headers = filename_from_headers(headers);
    if !from_headers.is_empty() {
        return from_headers;
    }
    unquote(basename(&url_path(url)))
}

/// Work out the format, falling back through weaker evidence as needed.
pub fn identify(
    fp: &dyn ReadAt,
    url: &str,
    headers: Option<&Headers>,
    overridden: Option<&str>,
) -> Result<Detection> {
    let det = identify_inner(fp, url, headers, overridden)?;
    info!("identified as {} via {}", det.fmt, det.via);
    let head = hex_spaced(&det.head[..det.head.len().min(16)]);
    debug!(
        "first bytes: {}",
        if head.is_empty() { "(nothing)" } else { &head }
    );
    Ok(det)
}

fn identify_inner(
    fp: &dyn ReadAt,
    url: &str,
    headers: Option<&Headers>,
    overridden: Option<&str>,
) -> Result<Detection> {
    let disposition = filename_from_headers(headers);
    let url_name = unquote(basename(&url_path(url)));
    let name = if disposition.is_empty() {
        url_name.clone()
    } else {
        disposition.clone()
    };
    let ctype = header(headers, "content-type").to_string();
    let head = fp.pread(0, HEAD)?;
    let det = |fmt: &str, via: String| Detection {
        fmt: fmt.to_string(),
        via,
        filename: name.clone(),
        head: head.clone(),
        content_type: ctype.clone(),
    };

    if let Some(fmt) = overridden.filter(|f| *f != "auto") {
        return Ok(det(fmt, "--archive-type".into()));
    }
    let magic = from_head(&head);
    if !magic.is_empty() {
        // A tar inside gzip/bzip2/zstd is indistinguishable from any other payload
        // without decompressing, so let the name name it — only to sharpen the error.
        if let Some(inner) = tar_inside(magic) {
            if from_name(&name) == inner {
                return Ok(det(inner, "magic bytes and filename".into()));
            }
        }
        return Ok(det(magic, "magic bytes".into()));
    }
    if has_eocd(fp)? {
        return Ok(det(ZIP, "trailing central directory".into()));
    }
    let fmt = from_name(&disposition);
    if !fmt.is_empty() {
        return Ok(det(
            fmt,
            format!("Content-Disposition filename {}", py_repr(&disposition)),
        ));
    }
    let fmt = from_content_type(&ctype);
    if !fmt.is_empty() {
        let mime = ctype.split(';').next().unwrap_or("").trim();
        return Ok(det(fmt, format!("Content-Type {}", py_repr(mime))));
    }
    let fmt = from_name(&url_name);
    if !fmt.is_empty() {
        return Ok(det(fmt, "URL extension".into()));
    }
    Ok(det(UNKNOWN, "nothing recognisable".into()))
}

pub fn describe(fmt: &str) -> &'static str {
    match fmt {
        ZIP => "ZIP archive",
        SEVENZIP => "7-Zip archive",
        XZ => "XZ stream",
        TAR => "POSIX tar archive",
        TAR_XZ => "tar inside an XZ stream",
        RAR => "RAR archive",
        GZIP => "gzip stream",
        BZIP2 => "bzip2 stream",
        ZSTD => "zstandard stream",
        TAR_GZ => "tar inside a gzip stream",
        TAR_BZ2 => "tar inside a bzip2 stream",
        TAR_ZST => "tar inside a zstandard stream",
        _ => "unrecognised data",
    }
}

/// Why this cannot be listed, in terms the reader can act on.
pub fn explain_unsupported(det: &Detection, size: u64) -> String {
    let handled = "rvtree handles .tar.xz, .zip, .7z, .rar and .tar";
    if let Some(name) = unindexed(&det.fmt) {
        let cost = if size > 0 {
            format!("downloading all {}", hb(size))
        } else {
            "downloading it whole".into()
        };
        return format!(
            "{} is not supported: {name} has no block index, so nothing in it can be reached \
             without decompressing everything before it — listing would mean {cost}. {handled}.",
            describe(&det.fmt)
        );
    }
    if det.fmt == UNKNOWN {
        let preview = hex_spaced(&det.head[..det.head.len().min(16)]);
        let preview = if preview.is_empty() {
            "(empty)".to_string()
        } else {
            preview
        };
        let ctype = if det.content_type.is_empty() {
            String::new()
        } else {
            format!(", Content-Type {}", py_repr(&det.content_type))
        };
        return format!(
            "could not identify this as an archive: it starts with {preview}{ctype}. A server error \
             page or a login redirect looks exactly like this. {handled} — pass --archive-type to \
             force one."
        );
    }
    format!("{} is not supported; {handled}", describe(&det.fmt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_mimes() {
        assert_eq!(from_name("Backup.TAR.XZ"), TAR_XZ);
        assert_eq!(from_name("a.tgz"), TAR_GZ);
        assert_eq!(from_name("a.bin"), "");
        assert_eq!(
            from_content_type("application/x-7z-compressed; q=1"),
            SEVENZIP
        );
        assert_eq!(from_content_type("application/octet-stream"), "");
    }

    #[test]
    fn content_disposition_forms() {
        let mut h = Headers::new();
        h.insert(
            "content-disposition".into(),
            "attachment; filename=\"dir\\\\a.zip\"".into(),
        );
        assert_eq!(filename_from_headers(Some(&h)), "a.zip");
        h.insert(
            "content-disposition".into(),
            "attachment; filename*=UTF-8''%C3%A9t%C3%A9.7z".into(),
        );
        assert_eq!(filename_from_headers(Some(&h)), "été.7z");
        h.insert("content-disposition".into(), "inline".into());
        assert_eq!(filename_from_headers(Some(&h)), "");
    }

    #[test]
    fn magic_wins() {
        assert_eq!(from_head(b"Rar!\x1a\x07\x01\x00rest"), RAR);
        assert_eq!(from_head(b"\xfd7zXZ\x00"), XZ);
        let mut tar = vec![0u8; 300];
        tar[257..263].copy_from_slice(b"ustar\x00");
        assert_eq!(from_head(&tar), TAR);
        assert_eq!(from_head(b""), "");
    }
}
