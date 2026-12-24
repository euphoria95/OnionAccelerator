//! Small formatting helpers shared across the crate.
//!
//! Several of these exist only to reproduce what the Python reference prints — its float
//! formatting, its `repr()` of a string, its thousands separator — because the output of
//! `rvtree list` is compared byte for byte against it.

use std::time::{SystemTime, UNIX_EPOCH};

/// `human_bytes` from the Python reference: whole bytes below 1 KiB, one decimal above.
pub fn human_bytes(n: f64) -> String {
    if n.abs() < 1024.0 {
        return format!("{} B", n.trunc() as i64);
    }
    let mut n = n;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB"] {
        n /= 1024.0;
        if n.abs() < 1024.0 || unit == "PiB" {
            return format!("{n:.1} {unit}");
        }
    }
    format!("{n:.1} PiB")
}

/// Convenience for the integer counters most callers hold.
pub fn hb(n: u64) -> String {
    human_bytes(n as f64)
}

pub fn human_duration(seconds: f64) -> String {
    if seconds < 90.0 {
        return format!("{seconds:.0} seconds");
    }
    if seconds < 5400.0 {
        return format!("{:.0} minutes", seconds / 60.0);
    }
    if seconds < 172_800.0 {
        return format!("{:.1} hours", seconds / 3600.0);
    }
    format!("{:.1} days", seconds / 86400.0)
}

/// Python's `f"{n:,}"`.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Python's `repr()` of a `str`, which error messages quote paths with.
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if (0x80..0xa0).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `bytes.hex(" ")`.
pub fn hex_spaced(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Days from 1970-01-01 to a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// UTC broken-down time for a Unix timestamp, to the second.
pub fn utc_parts(ts: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = ts.div_euclid(86400);
    let secs = ts.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    (
        y,
        m,
        d,
        (secs / 3600) as u32,
        ((secs % 3600) / 60) as u32,
        (secs % 60) as u32,
    )
}

/// `datetime.utcfromtimestamp(ts).strftime("%Y-%m-%d %H:%M")`.
pub fn utc_minute(ts: f64) -> Option<String> {
    // utcfromtimestamp rounds to the microsecond before truncating, so a value a hair
    // under a minute boundary lands on it exactly as Python's does.
    // The years are the ones its calendar has.
    let micros = (ts * 1e6).round();
    if !(-62_135_596_800e6..253_402_300_800e6).contains(&micros) {
        return None;
    }
    let (y, m, d, hh, mm, _) = utc_parts((micros as i64).div_euclid(1_000_000));
    Some(format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}"))
}

/// `time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())`.
pub fn now_iso() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss) = utc_parts(now);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// `calendar.timegm` over a broken-down UTC time, with Python's validation: the month
/// must be real, while day/hour/minute/second are plain arithmetic and may overflow.
pub fn timegm(y: i64, mon: u32, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    if !(1..=12).contains(&mon) || !(1..=9999).contains(&y) {
        return None;
    }
    let days = days_from_civil(y, mon, 1) + d - 1;
    Some(days * 86400 + h * 3600 + mi * 60 + s)
}

/// `posixpath.basename`.
pub fn basename(p: &str) -> &str {
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

/// `urllib.parse.unquote` (UTF-8, invalid sequences replaced).
pub fn unquote(s: &str) -> String {
    percent_encoding::percent_decode_str(s)
        .decode_utf8_lossy()
        .into_owned()
}

/// The path of a URL, as `urlsplit(url).path` gives it (still percent-encoded).
pub fn url_path(url: &str) -> String {
    let rest = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    match rest.find('/') {
        Some(i) => rest[i..].to_string(),
        None => String::new(),
    }
}

pub fn url_scheme(url: &str) -> String {
    match url.find("://") {
        Some(i) => url[..i].to_ascii_lowercase(),
        None => String::new(),
    }
}

/// A random lowercase hex token of `nbytes` bytes, as `secrets.token_hex`.
pub fn token_hex(nbytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; nbytes];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The first installed executable of that name on `PATH`, as `shutil.which`.
pub fn which(name: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_bytes_matches_python() {
        assert_eq!(human_bytes(0.0), "0 B");
        assert_eq!(human_bytes(1023.0), "1023 B");
        assert_eq!(human_bytes(1024.0), "1.0 KiB");
        assert_eq!(human_bytes(1536.0), "1.5 KiB");
        assert_eq!(human_bytes(4.0 * 1024.0 * 1024.0), "4.0 MiB");
        assert_eq!(human_bytes(1023.9), "1023 B");
    }

    #[test]
    fn thousands_groups() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn repr_quotes_like_python() {
        assert_eq!(py_repr("a/b"), "'a/b'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("x\ny"), "'x\\ny'");
    }

    #[test]
    fn calendar_round_trip() {
        assert_eq!(utc_minute(0.0).as_deref(), Some("1970-01-01 00:00"));
        assert_eq!(
            utc_minute(1_700_000_000.0).as_deref(),
            Some("2023-11-14 22:13")
        );
        assert_eq!(timegm(1970, 1, 1, 0, 0, 0), Some(0));
        assert_eq!(timegm(2023, 11, 14, 22, 13, 20), Some(1_700_000_000));
        assert_eq!(timegm(1980, 0, 0, 0, 0, 0), None);
        // Day zero is arithmetic, not an error, exactly as calendar.timegm treats it.
        assert_eq!(timegm(1980, 1, 0, 0, 0, 0), Some(315_446_400));
    }
}
