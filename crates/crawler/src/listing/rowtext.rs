//! Reading a listing row's *text*: the size, the timestamp, the junk.
//! crawler/listing/rowtext.py.
//!
//! Shared by every strategy that works from rendered rows, so `4.1K`, `512M` and
//! `02-Nov-2023 14:29` mean the same thing whichever strategy read them.

use fancy_regex::{NoExpand, Regex};
use std::sync::LazyLock;

/// 4.1K / 12M / 1.2 GiB / 4096 / 4096 bytes, never digits picked out of a filename.
static SIZE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?<![\w.])(\d+(?:[.,]\d+)?)\s*(K|M|G|T|P|KB|MB|GB|TB|PB|KIB|MIB|GIB|TIB|PIB|B|BYTES)?(?![\w.])",
    )
    .unwrap()
});

/// The date shapes the common autoindex implementations emit.
static DATE_RES: LazyLock<[Regex; 4]> = LazyLock::new(|| {
    [
        Regex::new(r"\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}(?::\d{2})?").unwrap(), // nginx, Caddy
        Regex::new(r"\d{2}-[A-Za-z]{3}-\d{4}\s+\d{2}:\d{2}(?::\d{2})?").unwrap(), // Apache
        Regex::new(r"\d{4}-[A-Za-z]{3}-\d{2}\s+\d{2}:\d{2}(?::\d{2})?").unwrap(), // lighttpd
        Regex::new(r"[A-Za-z]{3}\s+\d{1,2}\s+(?:\d{4}|\d{2}:\d{2})").unwrap(), // ls -l style
    ]
});

fn unit_multiplier(unit: Option<&str>) -> Option<u64> {
    let k = 1024u64;
    Some(match unit.map(str::to_uppercase).as_deref() {
        None | Some("B") | Some("BYTES") => 1,
        Some("K") | Some("KB") | Some("KIB") => k,
        Some("M") | Some("MB") | Some("MIB") => k.pow(2),
        Some("G") | Some("GB") | Some("GIB") => k.pow(3),
        Some("T") | Some("TB") | Some("TIB") => k.pow(4),
        Some("P") | Some("PB") | Some("PIB") => k.pow(5),
        _ => return None,
    })
}

/// Best-effort byte count from a listing row. The entry's own name and the timestamp are
/// taken out first, or `leak-2024.tar.gz` donates its year and `2023-11-02` its digits.
pub fn parse_size(row: &str, exclude: &str) -> Option<i64> {
    if row.is_empty() {
        return None;
    }
    let mut haystack = if exclude.is_empty() {
        row.to_string()
    } else {
        row.replacen(exclude, " ", 1)
    };
    for pattern in DATE_RES.iter() {
        haystack = pattern.replace_all(&haystack, NoExpand(" ")).into_owned();
    }
    let mut best: Option<i64> = None;
    for caps in SIZE_RE.captures_iter(&haystack).flatten() {
        let number = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let unit = caps.get(2).map(|m| m.as_str());
        let Some(mult) = unit_multiplier(unit) else {
            continue;
        };
        if unit.is_none() && number.contains('.') {
            continue; // a bare decimal is a version, not a size
        }
        let Ok(value) = number.replace(',', ".").parse::<f64>() else {
            continue;
        };
        let candidate = (value * mult as f64) as i64;
        let unitless = matches!(
            unit.map(str::to_uppercase).as_deref(),
            None | Some("B") | Some("BYTES")
        );
        if !unitless {
            return Some(candidate);
        }
        if best.is_none() {
            best = Some(candidate);
        }
    }
    best
}

/// The modification timestamp as it appears in the row, verbatim.
pub fn parse_date(row: &str) -> Option<String> {
    DATE_RES
        .iter()
        .find_map(|p| p.find(row).ok().flatten().map(|m| m.as_str().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_dates_read_as_the_reference_reads_them() {
        assert_eq!(
            parse_size("file.bin  02-Nov-2023 14:29  4.1K", "file.bin"),
            Some(4198)
        );
        assert_eq!(
            parse_size("leak-2024.tar.gz 2023-11-02 14:29 512", "leak-2024.tar.gz"),
            Some(512)
        );
        assert_eq!(parse_size("dir/ 2023-11-02 14:29 -", "dir/"), None);
        assert_eq!(parse_size("v1.2 4096 bytes", ""), Some(4096));
        assert_eq!(parse_size("1,5 MB", ""), Some(1572864));
        assert_eq!(
            parse_date("a 02-Nov-2023 14:29 b").as_deref(),
            Some("02-Nov-2023 14:29")
        );
        assert_eq!(parse_date("nothing"), None);
    }
}
