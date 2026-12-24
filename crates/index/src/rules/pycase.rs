//! Python's case rules for `(?i)` in a str pattern, and the sets of code points they make.
//!
//! `re` does not compare with `to_lowercase` or with Unicode's case folding. It compares
//! `_sre.unicode_tolower` (the simple lowercase mapping: U+0130 lowers to 'i') and then
//! adds a fixed list of equivalences from `re._casefix._EXTRA_CASES` (the dotless i, the
//! long s, final and medial sigma, and so on). Both are reproduced here, so `(?i)` means
//! the same set of characters on both sides rather than what fancy-regex's folding happens
//! to give.

use std::sync::OnceLock;

/// `_EXTRA_CASES` of CPython 3.14's `re/_casefix.py`, as it is.
pub const EXTRA: &[(u32, &[u32])] = &[
    (0x0069, &[0x0131]),
    (0x0073, &[0x017f]),
    (0x00b5, &[0x03bc]),
    (0x0131, &[0x0069]),
    (0x017f, &[0x0073]),
    (0x0345, &[0x03b9, 0x1fbe]),
    (0x0390, &[0x1fd3]),
    (0x03b0, &[0x1fe3]),
    (0x03b2, &[0x03d0]),
    (0x03b5, &[0x03f5]),
    (0x03b8, &[0x03d1]),
    (0x03b9, &[0x0345, 0x1fbe]),
    (0x03ba, &[0x03f0]),
    (0x03bc, &[0x00b5]),
    (0x03c0, &[0x03d6]),
    (0x03c1, &[0x03f1]),
    (0x03c2, &[0x03c3]),
    (0x03c3, &[0x03c2]),
    (0x03c6, &[0x03d5]),
    (0x03d0, &[0x03b2]),
    (0x03d1, &[0x03b8]),
    (0x03d5, &[0x03c6]),
    (0x03d6, &[0x03c0]),
    (0x03f0, &[0x03ba]),
    (0x03f1, &[0x03c1]),
    (0x03f5, &[0x03b5]),
    (0x0432, &[0x1c80]),
    (0x0434, &[0x1c81]),
    (0x043e, &[0x1c82]),
    (0x0441, &[0x1c83]),
    (0x0442, &[0x1c84, 0x1c85]),
    (0x044a, &[0x1c86]),
    (0x0463, &[0x1c87]),
    (0x1c80, &[0x0432]),
    (0x1c81, &[0x0434]),
    (0x1c82, &[0x043e]),
    (0x1c83, &[0x0441]),
    (0x1c84, &[0x0442, 0x1c85]),
    (0x1c85, &[0x0442, 0x1c84]),
    (0x1c86, &[0x044a]),
    (0x1c87, &[0x0463]),
    (0x1c88, &[0xa64b]),
    (0x1e61, &[0x1e9b]),
    (0x1e9b, &[0x1e61]),
    (0x1fbe, &[0x0345, 0x03b9]),
    (0x1fd3, &[0x0390]),
    (0x1fe3, &[0x03b0]),
    (0xa64b, &[0x1c88]),
    (0xfb05, &[0xfb06]),
    (0xfb06, &[0xfb05]),
];

/// Python's `_sre.unicode_tolower`: the simple lowercase of one code point.
pub fn lower(c: u32) -> u32 {
    match char::from_u32(c) {
        // The full mapping of U+0130 is "i" plus a combining dot; the simple one is "i".
        Some(ch) => ch.to_lowercase().next().map_or(c, |l| l as u32),
        None => c,
    }
}

/// Python's `_sre.ascii_tolower`: only A-Z change.
pub fn ascii_lower(c: u32) -> u32 {
    if (0x41..=0x5a).contains(&c) {
        c + 0x20
    } else {
        c
    }
}

/// Every code point whose lowercase differs from itself, with that lowercase, sorted.
/// About 1,460 entries; built once, on first use of a case-insensitive pattern.
pub fn cased() -> &'static [(u32, u32)] {
    static CASED: OnceLock<Vec<(u32, u32)>> = OnceLock::new();
    CASED.get_or_init(|| {
        (0..=0x10ffffu32)
            .filter(|&c| char::from_u32(c).is_some())
            .filter_map(|c| {
                let l = lower(c);
                (l != c).then_some((c, l))
            })
            .collect()
    })
}

/// Sorted, non-overlapping inclusive ranges of code points.
pub type Ranges = Vec<(u32, u32)>;

/// Sort and merge, so that `contains` can binary search.
pub fn normalize(mut r: Ranges) -> Ranges {
    r.sort_unstable();
    let mut out: Ranges = Vec::with_capacity(r.len());
    for (a, b) in r {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

pub fn contains(r: &[(u32, u32)], x: u32) -> bool {
    let i = r.partition_point(|&(_, hi)| hi < x);
    r.get(i).is_some_and(|&(lo, _)| lo <= x)
}

/// `r` without the code points in `points` (sorted, distinct).
fn subtract(r: &[(u32, u32)], points: &[u32]) -> Ranges {
    let mut out = Vec::new();
    let mut pi = 0;
    for &(a, b) in r {
        while pi < points.len() && points[pi] < a {
            pi += 1;
        }
        let mut cur = a;
        let mut j = pi;
        while j < points.len() && points[j] <= b {
            let p = points[j];
            if p > cur {
                out.push((cur, p - 1));
            }
            cur = p + 1;
            j += 1;
        }
        if cur <= b {
            out.push((cur, b));
        }
        pi = j;
    }
    out
}

/// The code points of `r` inside `lo..=hi`.
fn clip(r: &[(u32, u32)], lo: u32, hi: u32) -> Ranges {
    r.iter()
        .filter_map(|&(a, b)| {
            let (a, b) = (a.max(lo), b.min(hi));
            (a <= b).then_some((a, b))
        })
        .collect()
}

/// The code points that `(?i)` makes match a set `set` of code points.
///
/// Python compares `lower(x)` with a set of lowercased members (plus `EXTRA` equivalences),
/// so the matching set is every `x` whose lowercase is in that set. With `ascii` only A-Z
/// fold. Returns the closure as ranges.
pub fn closure(set: &[(u32, u32)], ascii: bool) -> Ranges {
    let set = normalize(set.to_vec());
    if ascii {
        let mut lowered: Ranges = (0..=127u32)
            .filter(|&c| contains(&set, c))
            .map(|c| (ascii_lower(c), ascii_lower(c)))
            .collect();
        lowered.extend(clip(&set, 128, u32::MAX));
        let lowered = normalize(lowered);
        let mut out: Ranges = (0..=127u32)
            .filter(|&c| contains(&lowered, ascii_lower(c)))
            .map(|c| (c, c))
            .collect();
        out.extend(clip(&lowered, 128, u32::MAX));
        return normalize(out);
    }
    let cased = cased();
    // The lowercase image of the set: members with no case stay, cased ones become their
    // lowercase; then Python's equivalences for each lowercase member.
    let mut image: Vec<u32> = Vec::new();
    let mut cased_in_set: Vec<u32> = Vec::new();
    for &(x, l) in cased {
        if contains(&set, x) {
            cased_in_set.push(x);
            image.push(l);
        }
    }
    let mut lowered = subtract(&set, &cased_in_set);
    lowered.extend(image.iter().map(|&l| (l, l)));
    let lowered = normalize(lowered);
    let mut extra: Ranges = Vec::new();
    for &(k, vs) in EXTRA {
        if contains(&lowered, k) {
            extra.extend(vs.iter().map(|&v| (v, v)));
        }
    }
    let lowered = normalize(lowered.into_iter().chain(extra).collect());
    // x matches iff lower(x) is in `lowered`: uncased x by themselves, cased x by their
    // lowercase. So the cased members of `lowered` leave it, and the cased x whose lowercase
    // is in it come back.
    let cased_out: Vec<u32> = cased
        .iter()
        .filter(|&&(x, _)| contains(&lowered, x))
        .map(|&(x, _)| x)
        .collect();
    let mut out = subtract(&lowered, &cased_out);
    out.extend(
        cased
            .iter()
            .filter(|&&(_, l)| contains(&lowered, l))
            .map(|&(x, _)| (x, x)),
    );
    normalize(out)
}
