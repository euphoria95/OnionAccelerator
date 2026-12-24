//! Python's `textwrap.fill`, for the arguments `--full-help` and `--help` use.
//!
//! The reference is rendered by `textwrap.fill` and `--full-help` has to stay
//! byte-identical to it, so this is a port of `TextWrapper` with its defaults
//! (`break_long_words`, `break_on_hyphens`, `drop_whitespace`, tabs expanded to 8,
//! no `max_lines`), not a reimplementation of the idea. The chunking regex is
//! `TextWrapper.wordsep_re` verbatim, which is why it needs `fancy_regex`'s lookbehind.
//! Lengths are counted in characters, as Python counts them.

use fancy_regex::Regex;
use std::sync::LazyLock;

const WS: &str = r"[\t\n\x0b\x0c\r ]";
const NWS: &str = r"[^\t\n\x0b\x0c\r ]";
const WP: &str = r#"[\w!"'&.,?]"#;
const LT: &str = r"[^\d\W]";

static WORDSEP: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = format!(
        r"({ws}+|(?<={wp})-{{2,}}(?=\w)|{nws}+?(?:-(?:(?<={lt}{{2}}-)|(?<={lt}-{lt}-))(?={lt}-?{lt})|(?={ws}|\z)|(?<={wp})(?=-{{2,}}\w)))",
        ws = WS,
        wp = WP,
        nws = NWS,
        lt = LT
    );
    Regex::new(&pattern).expect("wordsep_re")
});

fn is_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ')
}

fn len(s: &str) -> usize {
    s.chars().count()
}

/// `str.strip() == ''`
fn blank(s: &str) -> bool {
    s.trim().is_empty()
}

/// `str.expandtabs(8)` then every whitespace character to a space.
fn munge_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut col = 0;
    for c in text.chars() {
        match c {
            '\t' => {
                let n = 8 - col % 8;
                out.extend(std::iter::repeat_n(' ', n));
                col += n;
            }
            '\n' | '\r' => {
                out.push(' ');
                col = 0;
            }
            c if is_ws(c) => {
                out.push(' ');
                col += 1;
            }
            c => {
                out.push(c);
                col += 1;
            }
        }
    }
    out
}

/// `wordsep_re.split(text)` with the empty strings dropped.
fn split(text: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut last = 0;
    for m in WORDSEP.find_iter(text) {
        let m = m.expect("wordsep_re backtracking limit");
        if m.start() > last {
            chunks.push(text[last..m.start()].to_string());
        }
        if !m.as_str().is_empty() {
            chunks.push(m.as_str().to_string());
        }
        last = m.end();
    }
    if last < text.len() {
        chunks.push(text[last..].to_string());
    }
    chunks
}

fn take_chars(s: &str, n: usize) -> (String, String) {
    let at = s.char_indices().nth(n).map(|(i, _)| i).unwrap_or(s.len());
    (s[..at].to_string(), s[at..].to_string())
}

fn handle_long_word(
    chunks: &mut [String],
    cur_line: &mut Vec<String>,
    cur_len: usize,
    width: isize,
) {
    let space_left = if width < 1 {
        1
    } else {
        width - cur_len as isize
    };
    if space_left > 0 {
        let space_left = space_left as usize;
        let last = chunks.len() - 1;
        let chunk = chunks[last].clone();
        let mut end = space_left;
        if len(&chunk) > space_left {
            // break after last hyphen, but only if there are non-hyphens before it
            let chars: Vec<char> = chunk.chars().collect();
            if let Some(hyphen) = chars[..space_left].iter().rposition(|&c| c == '-') {
                if hyphen > 0 && chars[..hyphen].iter().any(|&c| c != '-') {
                    end = hyphen + 1;
                }
            }
        }
        let (head, tail) = take_chars(&chunk, end);
        cur_line.push(head);
        chunks[last] = tail;
    }
}

fn wrap_chunks(
    mut chunks: Vec<String>,
    width: usize,
    initial: &str,
    subsequent: &str,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    chunks.reverse();
    while !chunks.is_empty() {
        let mut cur_line: Vec<String> = Vec::new();
        let mut cur_len = 0usize;
        let indent = if lines.is_empty() {
            initial
        } else {
            subsequent
        };
        let line_width = width as isize - len(indent) as isize;

        if blank(chunks.last().unwrap()) && !lines.is_empty() {
            chunks.pop();
        }

        while let Some(next) = chunks.last() {
            let l = len(next);
            if (cur_len + l) as isize <= line_width {
                cur_len += l;
                cur_line.push(chunks.pop().unwrap());
            } else {
                break;
            }
        }

        if let Some(next) = chunks.last() {
            if len(next) as isize > line_width {
                handle_long_word(&mut chunks, &mut cur_line, cur_len, line_width);
            }
        }

        // (cur_len is not kept up to date past here: only max_lines, unported, reads it.)
        if cur_line.last().is_some_and(|c| blank(c)) {
            cur_line.pop();
        }

        if !cur_line.is_empty() {
            lines.push(format!("{indent}{}", cur_line.concat()));
        }
        // An exhausted chunk left behind by handle_long_word is an empty string; Python
        // pops it as a zero-length fit on the next pass.
        while chunks.last().is_some_and(|c| c.is_empty()) {
            chunks.pop();
        }
    }
    lines
}

/// `textwrap.wrap(text, width, initial_indent=, subsequent_indent=)`
pub fn wrap(
    text: &str,
    width: usize,
    initial_indent: &str,
    subsequent_indent: &str,
) -> Vec<String> {
    let chunks = split(&munge_whitespace(text));
    wrap_chunks(chunks, width, initial_indent, subsequent_indent)
}

/// `textwrap.fill(text, width, initial_indent=, subsequent_indent=)`
pub fn fill(text: &str, width: usize, initial_indent: &str, subsequent_indent: &str) -> String {
    wrap(text, width, initial_indent, subsequent_indent).join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_match_the_docstring_example() {
        assert_eq!(
            split("Look, goof-ball -- use the -b option!"),
            [
                "Look,", " ", "goof-", "ball", " ", "--", " ", "use", " ", "the", " ", "-b", " ",
                "option!"
            ]
        );
    }

    #[test]
    fn wraps_at_width_and_indents() {
        assert_eq!(
            fill("aaa bbb ccc ddd", 8, "  ", "    "),
            "  aaa\n    bbb\n    ccc\n    ddd"
        );
    }

    #[test]
    fn hyphenated_words_break_where_python_breaks_them() {
        // Expected values are textwrap.wrap's own output.
        assert_eq!(
            wrap("xx abcdef-ghijkl", 10, "", ""),
            ["xx abcdef-", "ghijkl"]
        );
        assert_eq!(
            wrap("xx abcdefgh-ijkl-mnopqrstuvwxyz", 10, "", ""),
            ["xx", "abcdefgh-", "ijkl-mnopq", "rstuvwxyz"]
        );
        // Only hyphens before it: no break at the hyphen.
        assert_eq!(
            wrap("--------abcdefghijkl", 10, "", ""),
            ["--------ab", "cdefghijkl"]
        );
    }

    #[test]
    fn a_word_too_long_for_any_line_is_cut() {
        assert_eq!(wrap("abcdefghij", 4, "", ""), ["abcd", "efgh", "ij"]);
    }
}
