//! Python's `re` dialect for str patterns, as the rule packs and the operator's scope file
//! write it. Python 3.14's `re._parser` decides what is accepted and where it fails; this
//! module follows that parser step for step, so a pattern is refused here exactly when
//! `re.compile` refuses it, with the same message and position.
//!
//! What Python means by a pattern and what fancy-regex means by the same text differ in
//! places: `\d \w \s \b` are Unicode in Python and differ in fancy-regex's definitions,
//! `$` matches before a final newline, `(?i)` folds by Python's lowercase, `\Z` is the end
//! of the string, a repeated look-around is legal, and a look-behind may only be fixed
//! width. So the parse tree is not handed to fancy-regex as written: [`translate`] writes
//! an equivalent pattern in fancy-regex's syntax, with every class spelled out. The same
//! tree answers [`backtracking_risk`], the guard that refuses a nested unbounded repeat.

use super::pycase::{self, normalize, Ranges};
use pycompat::py_repr;
use std::collections::HashMap;
use std::fmt::Write;

/// `_sre.MAXREPEAT` on a 64-bit CPython: a bound this large is "unbounded" or an error.
const MAXREPEAT: u128 = u32::MAX as u128;
/// `MAXWIDTH` of `re._parser`: widths saturate here.
const MAXWIDTH: u128 = 1 << 64;

/// The flags a pattern can carry. `u` and `a` are the type flags; `L` is refused for str.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub i: bool,
    pub m: bool,
    pub s: bool,
    pub x: bool,
    pub a: bool,
    pub u: bool,
}

impl Flags {
    /// `self` with `add` turned on and `del` turned off: how a scoped `(?flags-flags:...)` applies.
    fn apply(self, add: Flags, del: Flags) -> Flags {
        Flags {
            i: (self.i || add.i) && !del.i,
            m: (self.m || add.m) && !del.m,
            s: (self.s || add.s) && !del.s,
            x: (self.x || add.x) && !del.x,
            a: (self.a || add.a) && !del.a,
            u: (self.u || add.u) && !del.u,
        }
    }

    /// `self | other`, for global flags.
    fn union(self, other: Flags) -> Flags {
        self.apply(other, Flags::default())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cat {
    Digit,
    NotDigit,
    Space,
    NotSpace,
    Word,
    NotWord,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetItem {
    Ch(char),
    Range(char, char),
    Cat(Cat),
}

/// The zero-width assertions: `\A` and `^` (without m), `$` (without m), and so on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    Start,
    StartLine,
    End,
    EndLine,
    EndString,
    Boundary,
    NotBoundary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Greed {
    Greedy,
    Lazy,
    Possessive,
}

pub type Seq = Vec<Node>;

/// One item of a parsed pattern, with the flags it was written under.
#[derive(Clone, Debug)]
pub enum Node {
    Char {
        c: char,
        ci: bool,
        ascii: bool,
    },
    Any {
        dotall: bool,
    },
    Set {
        negate: bool,
        items: Vec<SetItem>,
        ci: bool,
        ascii: bool,
    },
    At {
        kind: At,
        ascii: bool,
    },
    /// `index` is the group number for a capturing group, None for `(?:...)`.
    Group {
        index: Option<usize>,
        body: Seq,
    },
    Repeat {
        min: u128,
        max: Option<u128>,
        greed: Greed,
        body: Seq,
    },
    Branch(Vec<Seq>),
    Look {
        behind: bool,
        negate: bool,
        body: Seq,
    },
    Backref {
        group: usize,
        ci: bool,
    },
    /// `forward` is set when the group is not closed where the conditional stands: it is
    /// unset there, so the conditional is decided by its `no` branch alone.
    Cond {
        group: usize,
        yes: Seq,
        no: Option<Seq>,
        forward: bool,
    },
    Atomic(Seq),
    /// `(?!)`, and `(?<!)`: an assertion that can never hold.
    Fail,
}

/// A parsed pattern: its tree, and the width of every group (index 0 unused).
pub struct Parsed {
    pub root: Seq,
    pub widths: Vec<Option<(u128, u128)>>,
}

/// Parse a Python str pattern as `re.compile` would, or say why it refuses it, in the
/// words `re.error` uses (`"missing ), unterminated subpattern at position 3"`).
pub fn parse(pattern: &str) -> Result<Parsed, String> {
    let mut p = Parser::new(pattern);
    let root = p.parse_sub(false, 0, Flags::default())?;
    if p.global.a && p.global.u {
        return Err("ASCII and UNICODE flags are incompatible".into());
    }
    if p.peek()?.is_some() {
        return Err(p.fmt_err("unbalanced parenthesis", p.pos));
    }
    for &(g, pos) in &p.refpos {
        if g >= p.widths.len() {
            return Err(fmt_error(
                pattern,
                &format!("invalid group reference {g}"),
                pos,
            ));
        }
    }
    check_lookbehinds(&root, &p.widths)?;
    check_forward_conditionals(&root, &mut Vec::new())?;
    Ok(Parsed {
        root,
        widths: p.widths,
    })
}

/// `re.error`'s text: the message, a position, and a line and column when the pattern has
/// more than one line.
fn fmt_error(pattern: &str, msg: &str, pos: usize) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let pos = pos.min(chars.len());
    let mut out = format!("{msg} at position {pos}");
    if chars.contains(&'\n') {
        let before = &chars[..pos];
        let line = before.iter().filter(|&&c| c == '\n').count() + 1;
        let col = match before.iter().rposition(|&c| c == '\n') {
            Some(nl) => pos - nl,
            None => pos + 1,
        };
        let _ = write!(out, " (line {line}, column {col})");
    }
    out
}

// ----------------------------------------------------------------------- the parser

struct Parser {
    src: Vec<char>,
    /// Where the next token starts: `Tokenizer.tell()` in re._parser.
    pos: usize,
    /// Per group, its width once it is closed; None while it is open. Index 0 is unused, as
    /// in re._parser's `groupwidths`, so `widths.len()` is the number of groups plus one.
    widths: Vec<Option<(u128, u128)>>,
    names: HashMap<String, usize>,
    /// Groups a conditional names by number before they exist: checked at the end.
    refpos: Vec<(usize, usize)>,
    /// Set while inside a look-behind: the group count at its start.
    lookbehind: Option<usize>,
    /// Flags given at the start of the pattern, which apply to all of it.
    global: Flags,
}

enum Paren {
    Node(Node),
    Nothing,
    Global,
}

impl Parser {
    fn new(pattern: &str) -> Parser {
        Parser {
            src: pattern.chars().collect(),
            pos: 0,
            widths: vec![None],
            names: HashMap::new(),
            refpos: Vec::new(),
            lookbehind: None,
            global: Flags::default(),
        }
    }

    fn fmt_err(&self, msg: &str, pos: usize) -> String {
        let text: String = self.src.iter().collect();
        fmt_error(&text, msg, pos)
    }

    /// `source.error(msg, offset)`: the error at `offset` characters before the next token.
    fn error_at(&self, msg: &str, offset: usize) -> String {
        self.fmt_err(msg, self.pos.saturating_sub(offset))
    }

    /// The next token: a character, or a backslash with the one after it.
    fn peek(&self) -> Result<Option<String>, String> {
        match self.src.get(self.pos) {
            None => Ok(None),
            Some('\\') => match self.src.get(self.pos + 1) {
                Some(&c) => Ok(Some(format!("\\{c}"))),
                None => Err(self.fmt_err("bad escape (end of pattern)", self.src.len() - 1)),
            },
            Some(&c) => Ok(Some(c.to_string())),
        }
    }

    fn get(&mut self) -> Result<Option<String>, String> {
        let token = self.peek()?;
        if let Some(t) = &token {
            self.pos += t.chars().count();
        }
        Ok(token)
    }

    fn matches(&mut self, token: &str) -> Result<bool, String> {
        if self.peek()?.as_deref() == Some(token) {
            self.get()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// `getwhile(n, charset)`: up to `n` tokens from `charset`, which are consumed.
    fn getwhile(&mut self, n: usize, charset: fn(char) -> bool) -> Result<String, String> {
        let mut out = String::new();
        for _ in 0..n {
            match self.peek()? {
                Some(t) if t.chars().count() == 1 && charset(t.chars().next().unwrap_or(' ')) => {
                    out.push_str(&t);
                    self.get()?;
                }
                _ => break,
            }
        }
        Ok(out)
    }

    /// `getuntil(terminator, name)`: the text up to `terminator`, which is consumed.
    fn getuntil(&mut self, terminator: &str, name: &str) -> Result<String, String> {
        let mut result = String::new();
        loop {
            let c = self.get()?;
            match c {
                None if result.is_empty() => {
                    return Err(self.fmt_err(&format!("missing {name}"), self.pos))
                }
                None => {
                    return Err(self.error_at(
                        &format!("missing {terminator}, unterminated name"),
                        result.chars().count(),
                    ))
                }
                Some(t) if t == terminator => {
                    if result.is_empty() {
                        return Err(self.error_at(&format!("missing {name}"), 1));
                    }
                    return Ok(result);
                }
                Some(t) => result.push_str(&t),
            }
        }
    }

    /// `checkgroupname`. Python accepts any identifier; this port takes ASCII ones, which is
    /// what a rule's group name can usefully be.
    fn checkgroupname(&self, name: &str, offset: usize) -> Result<(), String> {
        let mut chars = name.chars();
        let ok = match chars.next() {
            Some(c) => {
                (c == '_' || c.is_ascii_alphabetic())
                    && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
            }
            None => false,
        };
        if ok {
            Ok(())
        } else {
            Err(self.error_at(
                &format!("bad character in group name {}", py_repr(name)),
                name.chars().count() + offset,
            ))
        }
    }

    fn checkgroup(&self, gid: usize) -> bool {
        gid < self.widths.len() && self.widths[gid].is_some()
    }

    fn checklookbehindgroup(&self, gid: usize) -> Result<(), String> {
        if let Some(limit) = self.lookbehind {
            if !self.checkgroup(gid) {
                return Err(self.error_at("cannot refer to an open group", 0));
            }
            if gid >= limit {
                return Err(self.error_at(
                    "cannot refer to group defined in the same lookbehind subpattern",
                    0,
                ));
            }
        }
        Ok(())
    }

    /// `parse_sub`: alternatives separated by `|`.
    fn parse_sub(&mut self, verbose: bool, nested: usize, eff: Flags) -> Result<Seq, String> {
        let mut verbose = verbose;
        let mut eff = eff;
        let mut alts: Vec<Seq> = Vec::new();
        loop {
            let first = nested == 0 && alts.is_empty();
            alts.push(self.parse_alt(verbose, nested + 1, eff, first)?);
            if !self.matches("|")? {
                break;
            }
            if nested == 0 {
                verbose = self.global.x;
                eff = self.global;
            }
        }
        if alts.len() == 1 {
            return Ok(alts.pop().unwrap_or_default());
        }
        Ok(vec![Node::Branch(alts)])
    }

    /// `_parse`: one alternative, up to `|` or `)`.
    fn parse_alt(
        &mut self,
        verbose: bool,
        nested: usize,
        eff: Flags,
        first: bool,
    ) -> Result<Seq, String> {
        let mut verbose = verbose;
        let mut eff = eff;
        let mut seq: Seq = Vec::new();
        while let Some(this) = self.peek()? {
            if this == "|" || this == ")" {
                break;
            }
            self.get()?;
            if verbose {
                if matches!(this.as_str(), " " | "\t" | "\n" | "\r" | "\u{b}" | "\u{c}") {
                    continue;
                }
                if this == "#" {
                    while let Some(t) = self.get()? {
                        if t == "\n" {
                            break;
                        }
                    }
                    continue;
                }
            }
            if this.starts_with('\\') {
                let node = self.escape(&this, eff)?;
                seq.push(node);
                continue;
            }
            let c = this.chars().next().unwrap_or(' ');
            match c {
                '[' => {
                    let node = self.parse_class(eff)?;
                    seq.push(node);
                }
                '*' | '+' | '?' | '{' => self.repeat(&mut seq, &this, eff)?,
                '.' => seq.push(Node::Any { dotall: eff.s }),
                '(' => match self.paren(verbose, nested, eff, first && seq.is_empty())? {
                    Paren::Node(node) => seq.push(node),
                    Paren::Nothing => {}
                    Paren::Global => {
                        verbose = self.global.x;
                        eff = self.global;
                    }
                },
                '^' => seq.push(Node::At {
                    kind: if eff.m { At::StartLine } else { At::Start },
                    ascii: eff.a,
                }),
                '$' => seq.push(Node::At {
                    kind: if eff.m { At::EndLine } else { At::End },
                    ascii: eff.a,
                }),
                _ => seq.push(Node::Char {
                    c,
                    ci: eff.i,
                    ascii: eff.a,
                }),
            }
        }
        Ok(seq)
    }

    /// `_escape`: a backslash outside a class.
    fn escape(&mut self, esc: &str, eff: Flags) -> Result<Node, String> {
        let lit = |c: char| Node::Char {
            c,
            ci: eff.i,
            ascii: eff.a,
        };
        let cat = |c: Cat| Node::Set {
            negate: false,
            items: vec![SetItem::Cat(c)],
            ci: false,
            ascii: eff.a,
        };
        let at = |kind: At| Node::At { kind, ascii: eff.a };
        match esc {
            "\\A" => return Ok(at(At::Start)),
            "\\b" => return Ok(at(At::Boundary)),
            "\\B" => return Ok(at(At::NotBoundary)),
            "\\z" | "\\Z" => return Ok(at(At::EndString)),
            "\\d" => return Ok(cat(Cat::Digit)),
            "\\D" => return Ok(cat(Cat::NotDigit)),
            "\\s" => return Ok(cat(Cat::Space)),
            "\\S" => return Ok(cat(Cat::NotSpace)),
            "\\w" => return Ok(cat(Cat::Word)),
            "\\W" => return Ok(cat(Cat::NotWord)),
            "\\a" => return Ok(lit('\u{7}')),
            "\\f" => return Ok(lit('\u{c}')),
            "\\n" => return Ok(lit('\n')),
            "\\r" => return Ok(lit('\r')),
            "\\t" => return Ok(lit('\t')),
            "\\v" => return Ok(lit('\u{b}')),
            "\\\\" => return Ok(lit('\\')),
            _ => {}
        }
        let c1 = esc.chars().nth(1).unwrap_or('\\');
        match c1 {
            'x' | 'u' | 'U' => {
                let digits = match c1 {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let mut text = esc.to_string();
                text.push_str(&self.getwhile(digits, is_hex)?);
                if text.chars().count() != digits + 2 {
                    let len = text.chars().count();
                    return Err(self.error_at(&format!("incomplete escape {text}"), len));
                }
                let value = u32::from_str_radix(&text[2..], 16).unwrap_or(u32::MAX);
                return self.code_point(value, &text).map(lit);
            }
            'N' => return Err(self.named_escape()),
            '0' => {
                let mut text = esc.to_string();
                text.push_str(&self.getwhile(2, is_oct)?);
                let value = u32::from_str_radix(&text[1..], 8).unwrap_or(0);
                return Ok(lit(char::from_u32(value).unwrap_or('\0')));
            }
            '1'..='9' => {
                let mut text = esc.to_string();
                if let Some(t) = self.peek()? {
                    if t.len() == 1 && t.as_bytes()[0].is_ascii_digit() {
                        text.push_str(&t);
                        self.get()?;
                    }
                }
                let chars: Vec<char> = text.chars().collect();
                if chars.len() == 3 && is_oct(chars[1]) && is_oct(chars[2]) {
                    if let Some(t) = self.peek()? {
                        if t.len() == 1 && is_oct(t.chars().next().unwrap_or(' ')) {
                            text.push_str(&t);
                            self.get()?;
                            let value = u32::from_str_radix(&text[1..], 8).unwrap_or(0);
                            if value > 0o377 {
                                return Err(self.error_at(
                                    &format!("octal escape value {text} outside of range 0-0o377"),
                                    text.chars().count(),
                                ));
                            }
                            return Ok(lit(char::from_u32(value).unwrap_or('\0')));
                        }
                    }
                }
                let group: usize = text[1..].parse().unwrap_or(usize::MAX);
                let len = text.chars().count();
                if group < self.widths.len() {
                    if !self.checkgroup(group) {
                        return Err(self.error_at("cannot refer to an open group", len));
                    }
                    self.checklookbehindgroup(group)?;
                    return Ok(Node::Backref { group, ci: eff.i });
                }
                return Err(self.error_at(&format!("invalid group reference {group}"), len - 1));
            }
            _ => {}
        }
        if esc.chars().count() == 2 && !c1.is_ascii_alphabetic() {
            return Ok(lit(c1));
        }
        Err(self.error_at(&format!("bad escape {esc}"), esc.chars().count()))
    }

    /// A code point written as an escape. Python accepts a surrogate here; a Rust string
    /// cannot hold one, so this port refuses it with its own message.
    fn code_point(&self, value: u32, text: &str) -> Result<char, String> {
        if value > 0x10ffff {
            return Err(self.error_at(&format!("bad escape {text}"), text.chars().count()));
        }
        char::from_u32(value).ok_or_else(|| {
            self.error_at(
                &format!("surrogate code point {text} is not supported in a rule"),
                text.chars().count(),
            )
        })
    }

    /// `\N{name}` needs the Unicode name table, which this port does not carry. The error
    /// is this port's own; a `\uXXXX` escape says the same thing.
    fn named_escape(&mut self) -> String {
        match self.matches("{") {
            Ok(true) => {}
            Ok(false) => return self.error_at("missing {", 0),
            Err(e) => return e,
        }
        match self.getuntil("}", "character name") {
            Ok(name) => {
                format!("\\N{{{name}}} is not supported in a rule: write the character as \\uXXXX")
            }
            Err(e) => e,
        }
    }

    /// `_parse` at `[`: a set of characters, ranges and categories.
    fn parse_class(&mut self, eff: Flags) -> Result<Node, String> {
        let here = self.pos - 1;
        let negate = self.matches("^")?;
        let mut items: Vec<SetItem> = Vec::new();
        loop {
            let Some(this) = self.get()? else {
                return Err(self.fmt_err("unterminated character set", here));
            };
            if this == "]" && !items.is_empty() {
                break;
            }
            let code1 = if this.starts_with('\\') {
                self.class_escape(&this)?
            } else {
                Code::Ch(this.chars().next().unwrap_or(' '))
            };
            if self.matches("-")? {
                let Some(that) = self.get()? else {
                    return Err(self.fmt_err("unterminated character set", here));
                };
                if that == "]" {
                    items.push(code1.item());
                    items.push(SetItem::Ch('-'));
                    break;
                }
                let code2 = if that.starts_with('\\') {
                    self.class_escape(&that)?
                } else {
                    Code::Ch(that.chars().next().unwrap_or(' '))
                };
                let bad = || {
                    self.error_at(
                        &format!("bad character range {this}-{that}"),
                        this.chars().count() + 1 + that.chars().count(),
                    )
                };
                match (code1, code2) {
                    (Code::Ch(lo), Code::Ch(hi)) if hi >= lo => items.push(SetItem::Range(lo, hi)),
                    _ => return Err(bad()),
                }
            } else {
                items.push(code1.item());
            }
        }
        Ok(Node::Set {
            negate,
            items,
            ci: eff.i,
            ascii: eff.a,
        })
    }

    /// `_class_escape`: a backslash inside a class, where `\b` is a backspace.
    fn class_escape(&mut self, esc: &str) -> Result<Code, String> {
        let c1 = esc.chars().nth(1).unwrap_or('\\');
        match esc {
            "\\a" => return Ok(Code::Ch('\u{7}')),
            "\\b" => return Ok(Code::Ch('\u{8}')),
            "\\f" => return Ok(Code::Ch('\u{c}')),
            "\\n" => return Ok(Code::Ch('\n')),
            "\\r" => return Ok(Code::Ch('\r')),
            "\\t" => return Ok(Code::Ch('\t')),
            "\\v" => return Ok(Code::Ch('\u{b}')),
            "\\\\" => return Ok(Code::Ch('\\')),
            "\\d" => return Ok(Code::Cat(Cat::Digit)),
            "\\D" => return Ok(Code::Cat(Cat::NotDigit)),
            "\\s" => return Ok(Code::Cat(Cat::Space)),
            "\\S" => return Ok(Code::Cat(Cat::NotSpace)),
            "\\w" => return Ok(Code::Cat(Cat::Word)),
            "\\W" => return Ok(Code::Cat(Cat::NotWord)),
            _ => {}
        }
        match c1 {
            'x' | 'u' | 'U' => {
                let digits = match c1 {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let mut text = esc.to_string();
                text.push_str(&self.getwhile(digits, is_hex)?);
                if text.chars().count() != digits + 2 {
                    let len = text.chars().count();
                    return Err(self.error_at(&format!("incomplete escape {text}"), len));
                }
                let value = u32::from_str_radix(&text[2..], 16).unwrap_or(u32::MAX);
                return self.code_point(value, &text).map(Code::Ch);
            }
            'N' => return Err(self.named_escape()),
            _ if is_oct(c1) => {
                let mut text = esc.to_string();
                text.push_str(&self.getwhile(2, is_oct)?);
                let value = u32::from_str_radix(&text[1..], 8).unwrap_or(0);
                if value > 0o377 {
                    return Err(self.error_at(
                        &format!("octal escape value {text} outside of range 0-0o377"),
                        text.chars().count(),
                    ));
                }
                return Ok(Code::Ch(char::from_u32(value).unwrap_or('\0')));
            }
            _ => {}
        }
        if esc.chars().count() == 2 && !c1.is_ascii_alphabetic() && !c1.is_ascii_digit() {
            return Ok(Code::Ch(c1));
        }
        Err(self.error_at(&format!("bad escape {esc}"), esc.chars().count()))
    }

    /// `_parse` at a repeat character: `*`, `+`, `?` or `{m,n}` after an item.
    fn repeat(&mut self, seq: &mut Seq, this: &str, eff: Flags) -> Result<(), String> {
        let here = self.pos;
        let lit_brace = |seq: &mut Seq| {
            seq.push(Node::Char {
                c: '{',
                ci: eff.i,
                ascii: eff.a,
            })
        };
        let (min, max) = match this {
            "?" => (0, Some(1)),
            "*" => (0, None),
            "+" => (1, None),
            _ => {
                if self.peek()?.as_deref() == Some("}") {
                    lit_brace(seq);
                    return Ok(());
                }
                let lo = self.getwhile_digits()?;
                let hi = if self.matches(",")? {
                    self.getwhile_digits()?
                } else {
                    lo.clone()
                };
                if !self.matches("}")? {
                    lit_brace(seq);
                    self.pos = here;
                    return Ok(());
                }
                let min: u128 = if lo.is_empty() {
                    0
                } else {
                    lo.parse().unwrap_or(u128::MAX)
                };
                if min >= MAXREPEAT {
                    return Err("the repetition number is too large".into());
                }
                let max = if hi.is_empty() {
                    None
                } else {
                    let max: u128 = hi.parse().unwrap_or(u128::MAX);
                    if max >= MAXREPEAT {
                        return Err("the repetition number is too large".into());
                    }
                    if max < min {
                        return Err(self.fmt_err("min repeat greater than max repeat", here));
                    }
                    Some(max)
                };
                (min, max)
            }
        };
        let quantifier_at = here - this.chars().count();
        match seq.last() {
            None | Some(Node::At { .. }) => {
                return Err(self.fmt_err("nothing to repeat", quantifier_at));
            }
            Some(Node::Repeat { .. }) => {
                return Err(self.fmt_err("multiple repeat", quantifier_at));
            }
            Some(_) => {}
        }
        let item = seq.pop().unwrap_or(Node::Fail);
        let greed = if self.matches("?")? {
            Greed::Lazy
        } else if self.matches("+")? {
            Greed::Possessive
        } else {
            Greed::Greedy
        };
        seq.push(Node::Repeat {
            min,
            max,
            greed,
            body: vec![item],
        });
        Ok(())
    }

    fn getwhile_digits(&mut self) -> Result<String, String> {
        let mut out = String::new();
        while let Some(t) = self.peek()? {
            if t.len() == 1 && t.as_bytes()[0].is_ascii_digit() {
                out.push_str(&t);
                self.get()?;
            } else {
                break;
            }
        }
        Ok(out)
    }

    /// `(` and what follows it: a group, an assertion, a conditional, or inline flags.
    fn paren(
        &mut self,
        verbose: bool,
        nested: usize,
        eff: Flags,
        first_and_empty: bool,
    ) -> Result<Paren, String> {
        let start = self.pos - 1;
        let mut capture = true;
        let mut atomic = false;
        let mut name: Option<String> = None;
        let mut add = Flags::default();
        let mut del = Flags::default();
        if self.matches("?")? {
            let Some(ch) = self.get()? else {
                return Err(self.error_at("unexpected end of pattern", 0));
            };
            match ch.as_str() {
                "P" => {
                    if self.matches("<")? {
                        let n = self.getuntil(">", "group name")?;
                        self.checkgroupname(&n, 1)?;
                        name = Some(n);
                    } else if self.matches("=")? {
                        let n = self.getuntil(")", "group name")?;
                        self.checkgroupname(&n, 1)?;
                        let len = n.chars().count();
                        let Some(&gid) = self.names.get(&n) else {
                            return Err(self.error_at(
                                &format!("unknown group name {}", py_repr(&n)),
                                len + 1,
                            ));
                        };
                        if !self.checkgroup(gid) {
                            return Err(self.error_at("cannot refer to an open group", len + 1));
                        }
                        self.checklookbehindgroup(gid)?;
                        return Ok(Paren::Node(Node::Backref {
                            group: gid,
                            ci: eff.i,
                        }));
                    } else {
                        let Some(c2) = self.get()? else {
                            return Err(self.error_at("unexpected end of pattern", 0));
                        };
                        return Err(self.error_at(
                            &format!("unknown extension ?P{c2}"),
                            c2.chars().count() + 2,
                        ));
                    }
                }
                ":" => capture = false,
                "#" => {
                    loop {
                        if self.peek()?.is_none() {
                            return Err(self.fmt_err("missing ), unterminated comment", start));
                        }
                        if self.get()?.as_deref() == Some(")") {
                            break;
                        }
                    }
                    return Ok(Paren::Nothing);
                }
                "=" | "!" | "<" => {
                    let mut behind = false;
                    let mut negate = ch == "!";
                    let mut opened = false;
                    if ch == "<" {
                        let Some(c2) = self.get()? else {
                            return Err(self.error_at("unexpected end of pattern", 0));
                        };
                        if c2 != "=" && c2 != "!" {
                            return Err(self.error_at(
                                &format!("unknown extension ?<{c2}"),
                                c2.chars().count() + 2,
                            ));
                        }
                        behind = true;
                        negate = c2 == "!";
                        if self.lookbehind.is_none() {
                            self.lookbehind = Some(self.widths.len());
                            opened = true;
                        }
                    }
                    let body = self.parse_sub(verbose, nested + 1, eff)?;
                    if opened {
                        self.lookbehind = None;
                    }
                    if !self.matches(")")? {
                        return Err(self.fmt_err("missing ), unterminated subpattern", start));
                    }
                    if negate && body.is_empty() {
                        return Ok(Paren::Node(Node::Fail));
                    }
                    return Ok(Paren::Node(Node::Look {
                        behind,
                        negate,
                        body,
                    }));
                }
                "(" => {
                    return self
                        .conditional(verbose, nested, eff, start)
                        .map(Paren::Node)
                }
                ">" => {
                    capture = false;
                    atomic = true;
                }
                c if c == "-" || is_flag_token(c) => match self.parse_flags(c)? {
                    None => {
                        if !first_and_empty {
                            return Err(self.fmt_err(
                                "global flags not at the start of the expression",
                                start,
                            ));
                        }
                        return Ok(Paren::Global);
                    }
                    Some((a, d)) => {
                        add = a;
                        del = d;
                        capture = false;
                    }
                },
                other => {
                    return Err(self.error_at(
                        &format!("unknown extension ?{other}"),
                        other.chars().count() + 1,
                    ))
                }
            }
        }
        let index = if capture {
            Some(self.opengroup(name.as_deref())?)
        } else {
            None
        };
        let sub_verbose = (verbose || add.x) && !del.x;
        let body = self.parse_sub(sub_verbose, nested + 1, eff.apply(add, del))?;
        if !self.matches(")")? {
            return Err(self.fmt_err("missing ), unterminated subpattern", start));
        }
        if let Some(g) = index {
            self.widths[g] = Some(width(&body, &self.widths));
        }
        Ok(Paren::Node(if atomic {
            Node::Atomic(body)
        } else {
            Node::Group { index, body }
        }))
    }

    /// `State.opengroup`: the next group number, with its name if it has one.
    fn opengroup(&mut self, name: Option<&str>) -> Result<usize, String> {
        let gid = self.widths.len();
        self.widths.push(None);
        if let Some(name) = name {
            if let Some(&ogid) = self.names.get(name) {
                return Err(self.error_at(
                    &format!(
                        "redefinition of group name {} as group {gid}; was group {ogid}",
                        py_repr(name)
                    ),
                    name.chars().count() + 1,
                ));
            }
            self.names.insert(name.to_string(), gid);
        }
        Ok(gid)
    }

    /// `(?(name)yes|no)` and `(?(1)yes|no)`.
    fn conditional(
        &mut self,
        verbose: bool,
        nested: usize,
        eff: Flags,
        start: usize,
    ) -> Result<Node, String> {
        let condname = self.getuntil(")", "group name")?;
        let len = condname.chars().count();
        let group = if condname.chars().all(|c| c.is_ascii_digit()) {
            let n: usize = condname.parse().unwrap_or(usize::MAX);
            if n == 0 {
                return Err(self.error_at("bad group number", len + 1));
            }
            if !self.refpos.iter().any(|&(g, _)| g == n) {
                let pos = self.pos.saturating_sub(len + 1);
                self.refpos.push((n, pos));
            }
            n
        } else {
            self.checkgroupname(&condname, 1)?;
            match self.names.get(&condname) {
                Some(&g) => g,
                None => {
                    return Err(self.error_at(
                        &format!("unknown group name {}", py_repr(&condname)),
                        len + 1,
                    ))
                }
            }
        };
        self.checklookbehindgroup(group)?;
        let forward = !self.checkgroup(group);
        let yes = self.parse_alt(verbose, nested + 1, eff, false)?;
        let no = if self.matches("|")? {
            let no = self.parse_alt(verbose, nested + 1, eff, false)?;
            if self.peek()?.as_deref() == Some("|") {
                return Err(self.error_at("conditional backref with more than two branches", 0));
            }
            Some(no)
        } else {
            None
        };
        if !self.matches(")")? {
            return Err(self.fmt_err("missing ), unterminated subpattern", start));
        }
        Ok(Node::Cond {
            group,
            yes,
            no,
            forward,
        })
    }

    /// `_parse_flags`: `(?i)` at the start (a global flag), or `(?i-s:...)` (a scoped one).
    /// Returns None for a global flag, else the flags turned on and off.
    fn parse_flags(&mut self, first: &str) -> Result<Option<(Flags, Flags)>, String> {
        let mut add = Flags::default();
        let mut del = Flags::default();
        let mut ch: String = first.to_string();
        if first != "-" {
            loop {
                let flag = flag_of(&ch);
                if ch == "L" {
                    return Err(self.error_at(
                        "bad inline flags: cannot use 'L' flag with a str pattern",
                        0,
                    ));
                }
                add = add.union(flag);
                // a, u and L are one choice: a second one, or L, is a contradiction.
                if (flag.a || flag.u) && type_bits(add) != type_bits(flag) {
                    return Err(self.error_at(
                        "bad inline flags: flags 'a', 'u' and 'L' are incompatible",
                        0,
                    ));
                }
                let Some(next) = self.get()? else {
                    return Err(self.error_at("missing -, : or )", 0));
                };
                ch = next;
                if ch == ")" || ch == "-" || ch == ":" {
                    break;
                }
                if !is_flag_token(&ch) {
                    let msg = if is_alpha_token(&ch) {
                        "unknown flag"
                    } else {
                        "missing -, : or )"
                    };
                    return Err(self.error_at(msg, ch.chars().count()));
                }
            }
        }
        if ch == ")" {
            self.global = self.global.union(add);
            return Ok(None);
        }
        if ch == "-" {
            let Some(mut c) = self.get()? else {
                return Err(self.error_at("missing flag", 0));
            };
            if !is_flag_token(&c) {
                let msg = if is_alpha_token(&c) {
                    "unknown flag"
                } else {
                    "missing flag"
                };
                return Err(self.error_at(msg, c.chars().count()));
            }
            loop {
                let flag = flag_of(&c);
                if flag.a || flag.u {
                    return Err(self.error_at(
                        "bad inline flags: cannot turn off flags 'a', 'u' and 'L'",
                        0,
                    ));
                }
                del = del.union(flag);
                let Some(next) = self.get()? else {
                    return Err(self.error_at("missing :", 0));
                };
                c = next;
                if c == ":" {
                    break;
                }
                if !is_flag_token(&c) {
                    let msg = if is_alpha_token(&c) {
                        "unknown flag"
                    } else {
                        "missing :"
                    };
                    return Err(self.error_at(msg, c.chars().count()));
                }
            }
        }
        if add.i && del.i
            || add.m && del.m
            || add.s && del.s
            || add.x && del.x
            || add.a && del.a
            || add.u && del.u
        {
            return Err(self.error_at("bad inline flags: flag turned on and off", 1));
        }
        Ok(Some((add, del)))
    }
}

/// What a class item is before it is known whether it is a range's end.
#[derive(Clone, Copy)]
enum Code {
    Ch(char),
    Cat(Cat),
}

impl Code {
    fn item(self) -> SetItem {
        match self {
            Code::Ch(c) => SetItem::Ch(c),
            Code::Cat(c) => SetItem::Cat(c),
        }
    }
}

fn flag_of(c: &str) -> Flags {
    let mut f = Flags::default();
    match c {
        "i" => f.i = true,
        "m" => f.m = true,
        "s" => f.s = true,
        "x" => f.x = true,
        "a" => f.a = true,
        "u" => f.u = true,
        _ => {}
    }
    f
}

/// The type flags as bits (a = 1, u = 2): the one a pattern has, if any.
fn type_bits(f: Flags) -> u8 {
    (f.a as u8) | ((f.u as u8) << 1)
}

fn is_flag_token(t: &str) -> bool {
    matches!(t, "i" | "L" | "m" | "s" | "x" | "a" | "u")
}

fn is_alpha_token(t: &str) -> bool {
    t.chars().count() == 1 && t.chars().next().is_some_and(|c| c.is_alphabetic())
}

fn is_hex(c: char) -> bool {
    c.is_ascii_hexdigit()
}

fn is_oct(c: char) -> bool {
    ('0'..='7').contains(&c)
}

// ----------------------------------------------------------------------- widths

/// `SubPattern.getwidth()`: the shortest and longest a sequence can match.
pub fn width(seq: &[Node], widths: &[Option<(u128, u128)>]) -> (u128, u128) {
    let (mut lo, mut hi) = (0u128, 0u128);
    for node in seq {
        let (a, b) = node_width(node, widths);
        lo = (lo + a).min(MAXWIDTH);
        hi = (hi + b).min(MAXWIDTH);
    }
    (lo, hi)
}

fn node_width(node: &Node, widths: &[Option<(u128, u128)>]) -> (u128, u128) {
    match node {
        Node::Char { .. } | Node::Any { .. } | Node::Set { .. } => (1, 1),
        Node::At { .. } | Node::Look { .. } | Node::Fail => (0, 0),
        Node::Group { body, .. } | Node::Atomic(body) => width(body, widths),
        Node::Repeat { min, max, body, .. } => {
            let (i, j) = width(body, widths);
            let lo = (i * min).min(MAXWIDTH);
            let hi = match max {
                None if j != 0 => MAXWIDTH,
                None => 0,
                Some(max) => (j * max).min(MAXWIDTH),
            };
            (lo, hi)
        }
        Node::Branch(alts) => {
            let (mut i, mut j) = (MAXWIDTH, 0u128);
            for alt in alts {
                let (l, h) = width(alt, widths);
                i = i.min(l);
                j = j.max(h);
            }
            (i, j)
        }
        Node::Backref { group, .. } => widths.get(*group).copied().flatten().unwrap_or((0, 0)),
        Node::Cond { yes, no, .. } => {
            let (mut i, j) = width(yes, widths);
            let mut hi = j;
            match no {
                Some(no) => {
                    let (l, h) = width(no, widths);
                    i = i.min(l);
                    hi = hi.max(h);
                }
                None => i = 0,
            }
            (i, hi)
        }
    }
}

/// `_compile`'s check on look-behinds: each must have one fixed width.
fn check_lookbehinds(seq: &[Node], widths: &[Option<(u128, u128)>]) -> Result<(), String> {
    for node in seq {
        if let Node::Look {
            behind: true, body, ..
        } = node
        {
            let (lo, hi) = width(body, widths);
            if lo != hi {
                return Err("look-behind requires fixed-width pattern".into());
            }
        }
        for child in children(node) {
            check_lookbehinds(child, widths)?;
        }
    }
    Ok(())
}

/// A conditional on a group that is set later does not work the same way in a loop: the
/// group may be set by an earlier pass round it. That is refused, not guessed at.
fn check_forward_conditionals(seq: &[Node], loops: &mut Vec<Vec<usize>>) -> Result<(), String> {
    for node in seq {
        if let Node::Cond {
            group,
            forward: true,
            ..
        } = node
        {
            if loops.iter().any(|groups| groups.contains(group)) {
                return Err(format!(
                    "a conditional on group {group}, which is only set later, inside a repeat, \
                     is not supported in a rule"
                ));
            }
        }
        if let Node::Repeat { body, max, .. } = node {
            // A body that can run at most once is no loop: nothing earlier in the match can
            // have set a group inside it.
            let loops_back = !matches!(max, Some(0) | Some(1));
            let mut groups = Vec::new();
            collect_groups(body, &mut groups);
            if loops_back {
                loops.push(groups);
            }
            check_forward_conditionals(body, loops)?;
            if loops_back {
                loops.pop();
            }
            continue;
        }
        for child in children(node) {
            check_forward_conditionals(child, loops)?;
        }
    }
    Ok(())
}

fn collect_groups(seq: &[Node], out: &mut Vec<usize>) {
    for node in seq {
        if let Node::Group { index: Some(g), .. } = node {
            out.push(*g);
        }
        for child in children(node) {
            collect_groups(child, out);
        }
    }
}

fn children(node: &Node) -> Vec<&Seq> {
    match node {
        Node::Group { body, .. }
        | Node::Repeat { body, .. }
        | Node::Look { body, .. }
        | Node::Atomic(body) => {
            vec![body]
        }
        Node::Branch(alts) => alts.iter().collect(),
        Node::Cond { yes, no, .. } => {
            let mut out = vec![yes];
            out.extend(no.iter());
            out
        }
        _ => Vec::new(),
    }
}

// ----------------------------------------------------------------------- the guard

/// Why `root` can backtrack exponentially, or None: a repeat with no upper bound inside
/// another one with no upper bound. Walks the same tree the parser built, through groups,
/// branches, look-arounds and conditionals.
pub fn backtracking_risk(root: &[Node]) -> Option<&'static str> {
    has_unbounded(root, false).then_some("a repeat inside an unbounded repeat")
}

fn has_unbounded(seq: &[Node], inside: bool) -> bool {
    seq.iter().any(|node| {
        let unbounded = matches!(node, Node::Repeat { max: None, .. });
        if unbounded && inside {
            return true;
        }
        children(node)
            .into_iter()
            .any(|c| has_unbounded(c, inside || unbounded))
    })
}

// ----------------------------------------------------------------------- the translation

const SPACE_UNI: &[(u32, u32)] = &[
    (0x09, 0x0d),
    (0x1c, 0x20),
    (0x85, 0x85),
    (0xa0, 0xa0),
    (0x1680, 0x1680),
    (0x2000, 0x200a),
    (0x2028, 0x2029),
    (0x202f, 0x202f),
    (0x205f, 0x205f),
    (0x3000, 0x3000),
];
const SPACE_ASCII: &[(u32, u32)] = &[(0x09, 0x0d), (0x20, 0x20)];

/// Python's `str.isspace()`, which is also what `\s` means in a Python str pattern. The
/// separator characters 0x1c-0x1f count here, though Rust's `char::is_whitespace` says no.
pub fn is_py_space(c: char) -> bool {
    SPACE_UNI
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&(c as u32)))
}
const DIGIT_ASCII: &[(u32, u32)] = &[(0x30, 0x39)];
const WORD_ASCII: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5a), (0x5f, 0x5f), (0x61, 0x7a)];
const ANY_CHAR: &str = "[\\x{0}-\\x{10FFFF}]";

fn class_of(ranges: &[(u32, u32)], negate: bool) -> String {
    let mut s = String::from(if negate { "[^" } else { "[" });
    for &(a, b) in ranges {
        if a == b {
            let _ = write!(s, "\\x{{{a:X}}}");
        } else {
            let _ = write!(s, "\\x{{{a:X}}}-\\x{{{b:X}}}");
        }
    }
    s.push(']');
    s
}

/// One category, as a fancy-regex atom.
fn cat_atom(cat: Cat, ascii: bool) -> String {
    match (cat, ascii) {
        (Cat::Digit, false) => "\\p{Nd}".into(),
        (Cat::NotDigit, false) => "\\P{Nd}".into(),
        (Cat::Word, false) => "[\\p{L}\\p{N}_]".into(),
        (Cat::NotWord, false) => "[^\\p{L}\\p{N}_]".into(),
        (Cat::Space, false) => class_of(SPACE_UNI, false),
        (Cat::NotSpace, false) => class_of(SPACE_UNI, true),
        (Cat::Digit, true) => class_of(DIGIT_ASCII, false),
        (Cat::NotDigit, true) => class_of(DIGIT_ASCII, true),
        (Cat::Word, true) => class_of(WORD_ASCII, false),
        (Cat::NotWord, true) => class_of(WORD_ASCII, true),
        (Cat::Space, true) => class_of(SPACE_ASCII, false),
        (Cat::NotSpace, true) => class_of(SPACE_ASCII, true),
    }
}

/// A set of items as one fancy-regex atom, with Python's case folding and categories.
fn emit_set(negate: bool, items: &[SetItem], ci: bool, ascii: bool) -> String {
    let mut ranges: Ranges = Vec::new();
    let mut cats: Vec<Cat> = Vec::new();
    for item in items {
        match *item {
            SetItem::Ch(c) => ranges.push((c as u32, c as u32)),
            SetItem::Range(lo, hi) => ranges.push((lo as u32, hi as u32)),
            SetItem::Cat(c) => cats.push(c),
        }
    }
    let ranges = if ci {
        pycase::closure(&normalize(ranges), ascii)
    } else {
        normalize(ranges)
    };
    let mut parts: Vec<String> = Vec::new();
    if !ranges.is_empty() {
        parts.push(class_of(&ranges, false));
    }
    let simple = parts.len();
    parts.extend(cats.iter().map(|&c| cat_atom(c, ascii)));
    if parts.is_empty() {
        return if negate {
            ANY_CHAR.into()
        } else {
            "(?!)".into()
        };
    }
    if !negate {
        return if parts.len() == 1 {
            parts.remove(0)
        } else {
            format!("(?:{})", parts.join("|"))
        };
    }
    if simple == 1 && parts.len() == 1 {
        return class_of(&ranges, true);
    }
    let union = if parts.len() == 1 {
        parts.remove(0)
    } else {
        format!("(?:{})", parts.join("|"))
    };
    format!("(?:(?!{union}){ANY_CHAR})")
}

fn emit_seq(seq: &[Node], widths: &[Option<(u128, u128)>], out: &mut String) {
    for node in seq {
        emit_node(node, widths, out);
    }
}

fn emit_node(node: &Node, widths: &[Option<(u128, u128)>], out: &mut String) {
    match node {
        Node::Char { c, ci, ascii } => {
            if *ci {
                out.push_str(&emit_set(false, &[SetItem::Ch(*c)], true, *ascii));
            } else {
                let _ = write!(out, "\\x{{{:X}}}", *c as u32);
            }
        }
        Node::Any { dotall } => out.push_str(&if *dotall {
            ANY_CHAR.to_string()
        } else {
            "[^\\x{A}]".to_string()
        }),
        Node::Set {
            negate,
            items,
            ci,
            ascii,
        } => out.push_str(&emit_set(*negate, items, *ci, *ascii)),
        Node::At { kind, ascii } => {
            let word = if *ascii {
                "[a-zA-Z0-9_]"
            } else {
                "[\\p{L}\\p{N}_]"
            };
            match kind {
                At::Start => out.push_str("\\A"),
                At::StartLine => out.push_str("(?m:^)"),
                // Python's `$` also matches before one newline at the very end.
                At::End => out.push_str("(?=\\x{A}?\\z)"),
                At::EndLine => out.push_str("(?m:$)"),
                At::EndString => out.push_str("\\z"),
                At::Boundary => {
                    let _ = write!(out, "(?:(?<={word})(?!{word})|(?<!{word})(?={word}))");
                }
                At::NotBoundary => {
                    let _ = write!(out, "(?:(?<={word})(?={word})|(?<!{word})(?!{word}))");
                }
            }
        }
        Node::Group { index, body } => {
            out.push_str(if index.is_some() { "(" } else { "(?:" });
            emit_seq(body, widths, out);
            out.push(')');
        }
        Node::Repeat {
            min,
            max,
            greed,
            body,
        } => emit_repeat(*min, *max, *greed, body, widths, out),
        Node::Branch(alts) => {
            out.push_str("(?:");
            for (k, alt) in alts.iter().enumerate() {
                if k > 0 {
                    out.push('|');
                }
                emit_seq(alt, widths, out);
            }
            out.push(')');
        }
        Node::Look {
            behind,
            negate,
            body,
        } => {
            out.push_str(match (behind, negate) {
                (false, false) => "(?=",
                (false, true) => "(?!",
                (true, false) => "(?<=",
                (true, true) => "(?<!",
            });
            emit_seq(body, widths, out);
            out.push(')');
        }
        Node::Backref { group, ci } => {
            if *ci {
                let _ = write!(out, "(?i:\\{group})");
            } else {
                let _ = write!(out, "(?:\\{group})");
            }
        }
        Node::Cond {
            group,
            yes,
            no,
            forward,
        } => {
            if *forward {
                // The group is unset here, so only the `no` branch can match. The `yes`
                // branch stays, behind a lookahead that never holds, so the groups in it keep
                // their numbers.
                out.push_str("(?:(?!)");
                emit_seq(yes, widths, out);
                out.push('|');
                if let Some(no) = no {
                    out.push_str("(?:");
                    emit_seq(no, widths, out);
                    out.push(')');
                }
                out.push(')');
                return;
            }
            let _ = write!(out, "(?({group})(?:");
            emit_seq(yes, widths, out);
            out.push(')');
            if let Some(no) = no {
                out.push_str("|(?:");
                emit_seq(no, widths, out);
                out.push(')');
            }
            out.push(')');
        }
        Node::Atomic(body) => {
            out.push_str("(?>");
            emit_seq(body, widths, out);
            out.push(')');
        }
        Node::Fail => out.push_str("(?!)"),
    }
}

fn emit_repeat(
    min: u128,
    max: Option<u128>,
    greed: Greed,
    body: &[Node],
    widths: &[Option<(u128, u128)>],
    out: &mut String,
) {
    let mut inner = String::new();
    emit_seq(body, widths, &mut inner);
    let (_, body_hi) = width(body, widths);
    if max == Some(0) {
        // Never matches, but the groups inside keep their numbers. An alternation, not a
        // repeat: fancy-regex refuses a repeat of something that matches nothing.
        let _ = write!(out, "(?:(?!){inner}|)");
        return;
    }
    if body_hi == 0 {
        // A repeat of something that matches nothing: one try, or none, which is all Python's
        // loop can do with an empty body, and keeps the captures of that try.
        let skip = if min >= 1 { "" } else { "|" };
        let text = match (min >= 1, greed) {
            (true, _) => format!("(?:{inner})"),
            (false, Greed::Lazy) => format!("(?:|{inner})"),
            (false, Greed::Greedy) => format!("(?:{inner}{skip})"),
            (false, Greed::Possessive) => format!("(?>(?:{inner}|))"),
        };
        out.push_str(&text);
        return;
    }
    let quant = match (min, max) {
        (0, None) => "*".to_string(),
        (1, None) => "+".to_string(),
        (0, Some(1)) => "?".to_string(),
        (m, None) => format!("{{{m},}}"),
        (m, Some(n)) if m == n => format!("{{{m}}}"),
        (m, Some(n)) => format!("{{{m},{n}}}"),
    };
    match greed {
        Greed::Greedy => {
            let _ = write!(out, "(?:{inner}){quant}");
        }
        Greed::Lazy => {
            let _ = write!(out, "(?:{inner}){quant}?");
        }
        Greed::Possessive => {
            let _ = write!(out, "(?>(?:{inner}){quant})");
        }
    }
}

/// The pattern in fancy-regex's syntax, with Python's meaning.
pub fn translate(parsed: &Parsed) -> String {
    let mut out = String::new();
    emit_seq(&parsed.root, &parsed.widths, &mut out);
    out
}

/// A plain regular expression that matches somewhere in every text `parsed` matches in, and in
/// others too: whatever cannot be said without look-around or backtracking is left out or
/// widened. It has no such parts, so many of them can be tried in one linear pass, and only the
/// patterns it lets through need the exact engine.
pub fn sieve(parsed: &Parsed) -> String {
    let mut out = String::new();
    sieve_seq(&parsed.root, &mut out);
    out
}

fn sieve_seq(seq: &[Node], out: &mut String) {
    for node in seq {
        sieve_node(node, out);
    }
}

fn sieve_group(body: &[Node], out: &mut String) {
    out.push_str("(?:");
    sieve_seq(body, out);
    out.push(')');
}

fn sieve_node(node: &Node, out: &mut String) {
    match node {
        Node::Char { .. } | Node::Any { .. } | Node::Set { .. } => {
            let mut atom = String::new();
            emit_node(node, &[], &mut atom);
            // A negated set with a category in it is written with a look-ahead.
            out.push_str(if atom.contains("(?!") {
                ANY_CHAR
            } else {
                &atom
            });
        }
        Node::At {
            kind: At::Start, ..
        } => out.push_str("\\A"),
        // Each of these only narrows where the rest may match.
        Node::At { .. } | Node::Look { .. } | Node::Fail => {}
        Node::Group { body, .. } | Node::Atomic(body) => sieve_group(body, out),
        Node::Repeat { min, max, body, .. } => {
            if *max == Some(0) {
                return;
            }
            sieve_group(body, out);
            // The counts are left out: they can be too large to build.
            out.push_str(match (min, max) {
                (0, Some(1)) => "?",
                (0, _) => "*",
                (1, Some(1)) => "",
                _ => "+",
            });
        }
        Node::Branch(alts) => {
            out.push_str("(?:");
            for (k, alt) in alts.iter().enumerate() {
                if k > 0 {
                    out.push('|');
                }
                sieve_seq(alt, out);
            }
            out.push(')');
        }
        Node::Backref { .. } => {
            out.push_str(ANY_CHAR);
            out.push('*');
        }
        Node::Cond { yes, no, .. } => {
            out.push_str("(?:");
            sieve_seq(yes, out);
            out.push('|');
            sieve_seq(no.as_deref().unwrap_or(&[]), out);
            out.push(')');
        }
    }
}
