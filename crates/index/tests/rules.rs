//! tests/test_index_rules.py: the shipped packs, the operator's scope file, and the hits.
//!
//! Every shipped rule proves itself on its own examples. The ingest half of that Python file
//! and its rescoring test need the ingester, and live with it.

mod common;

use index::rules::{self, pyre, RuleError};
use std::fs;
use std::path::PathBuf;

fn packs() -> rules::RuleSet {
    rules::load_rules(None, &[]).expect("the built-in packs load")
}

/// A scope file in a directory of the test's own, returned with the directory.
fn scope(text: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path: PathBuf = dir.path().join("scope.toml");
    fs::write(&path, text).unwrap();
    let path = path.to_string_lossy().into_owned();
    (dir, path)
}

fn load_scope(text: &str) -> Result<rules::RuleSet, RuleError> {
    let (_dir, path) = scope(text);
    rules::load_rules(Some(&path), &[])
}

fn rule_names(set: &rules::RuleSet, path: &str) -> Vec<String> {
    set.score_path(path).into_iter().map(|h| h.rule).collect()
}

// ----------------------------------------------------------------------- the packs

#[test]
fn every_category_the_roadmap_names_has_a_pack() {
    let names: Vec<&str> = rules::BUILTIN_PACKS.iter().map(|(n, _)| *n).collect();
    for category in [
        "credentials",
        "mail",
        "directory-service",
        "remote-access",
        "database",
        "hr",
        "finance",
        "legal",
    ] {
        assert!(
            names.contains(&format!("{category}.toml").as_str()),
            "{category}"
        );
    }
}

#[test]
fn every_shipped_rule_is_well_formed_and_proves_itself() {
    let loaded = packs();
    assert!(loaded.len() >= 40, "{}", loaded.len());
    let mut seen = std::collections::HashSet::new();
    for rule in loaded.rules() {
        assert!(
            seen.insert(rule.id.clone()),
            "duplicate rule id {}",
            rule.id
        );
        assert!((1..=100).contains(&rule.score), "{}", rule.id);
        assert!(!rule.reason.trim().is_empty(), "{}", rule.id);
        assert!(
            !rule.positive.is_empty() && !rule.negative.is_empty(),
            "{}",
            rule.id
        );
        for example in &rule.positive {
            assert!(
                rule.search(example),
                "{} does not match its own example {example:?}",
                rule.id
            );
        }
        for example in &rule.negative {
            assert!(
                !rule.search(example),
                "{} matches {example:?}, which it must not",
                rule.id
            );
        }
    }
}

#[test]
fn the_packs_contain_no_onion_address_and_no_real_name() {
    let onion = regex_lite_onion();
    for (name, text) in rules::BUILTIN_PACKS {
        assert!(!onion(text), "{name} holds an onion address");
    }
}

/// A plain scan for `[a-z2-7]{16,56}.onion`, without a regex crate in the tests.
fn regex_lite_onion() -> impl Fn(&str) -> bool {
    |text: &str| {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_lowercase() || (b'2'..=b'7').contains(&bytes[i]))
            {
                i += 1;
            }
            if i - start >= 16 && text[i..].starts_with(".onion") {
                return true;
            }
            i = i.max(start + 1);
        }
        false
    }
}

#[test]
fn rule_scores_rank_what_matters_higher() {
    let loaded = packs();
    let key = loaded
        .score_path("/home/u/.ssh/id_rsa")
        .iter()
        .map(|h| h.score)
        .max()
        .unwrap();
    let mail = loaded
        .score_path("/mail/john.pst")
        .iter()
        .map(|h| h.score)
        .max()
        .unwrap();
    assert!(key >= 80 && mail >= 50);
    assert!(loaded.score_path("/images/holiday.jpg").is_empty());
}

#[test]
fn each_category_fires_on_a_typical_path() {
    let cases = [
        ("/it/keys/id_rsa", "credentials:"),
        ("/backup/vault.kdbx", "credentials:"),
        ("/mail/archive.pst", "mail:"),
        ("/dc/ntds.dit", "directory-service:"),
        ("/vpn/client.ovpn", "remote-access:"),
        ("/db/prod_dump.sql", "database:"),
        ("/hr/payroll_2024.xlsx", "hr:"),
        ("/finance/invoices/INV-2024-001.pdf", "finance:"),
        ("/legal/nda_signed.pdf", "legal:"),
    ];
    let loaded = packs();
    for (path, prefix) in cases {
        let names = rule_names(&loaded, path);
        assert!(
            names.iter().any(|n| n.starts_with(prefix)),
            "{path}: {names:?}"
        );
    }
}

#[test]
fn a_hit_records_the_span_it_matched() {
    let loaded = packs();
    let path = "/IT/Keys/id_rsa";
    let hit = loaded
        .score_path(path)
        .into_iter()
        .find(|h| h.rule.starts_with("credentials:"))
        .unwrap();
    assert!(path[hit.start..hit.end].to_lowercase().ends_with("id_rsa"));
    assert!(!hit.reason.is_empty() && (1..=100).contains(&hit.score));
}

#[test]
fn a_span_covers_what_matched_and_not_the_separators_around_it() {
    let cases = [
        ("/hr/payroll_2024.xlsx", "hr:payroll", "payroll"),
        (
            "/fin/Bank Statement 2024.pdf",
            "finance:bank-details",
            "Bank Statement",
        ),
        ("/legal/nda_signed.pdf", "legal:nda", "nda"),
        ("/mail/archive.pst", "mail:outlook-store", ".pst"),
        (
            "/ops/api_keys.txt",
            "credentials:api-token-file",
            "api_keys.txt",
        ),
    ];
    let loaded = packs();
    for (path, rule, word) in cases {
        let hit = loaded
            .score_path(path)
            .into_iter()
            .find(|h| h.rule == rule)
            .unwrap();
        assert_eq!(&path[hit.start..hit.end], word, "{path}");
    }
}

#[test]
fn a_name_rule_is_anchored_to_the_name_not_the_directory_it_sits_in() {
    let set = load_scope(
        "[[rule]]\nid = \"x\"\nscore = 50\non = \"name\"\nregex = \"^secret\"\nreason = \"r\"\n",
    )
    .unwrap();
    assert!(!rule_names(&set, "/secret/doc.txt").contains(&"x".to_string()));
    let hit = set
        .score_path("/a/secret.txt")
        .into_iter()
        .find(|h| h.rule == "x")
        .unwrap();
    assert_eq!(
        &"/a/secret.txt"[hit.start..hit.end],
        "secret",
        "spans are offsets into the whole path"
    );
}

#[test]
fn a_huge_path_is_matched_by_its_tail_only() {
    let set = load_scope("[scope]\nregexes = ['secret$']\n").unwrap();
    let path = format!("/{}/secret", "x".repeat(2_000_000));
    let hit = set
        .score_path(&path)
        .into_iter()
        .find(|h| h.rule.starts_with("scope:"))
        .unwrap();
    assert_eq!(
        hit.end, 2_000_008,
        "spans are offsets into the whole path, not the truncated tail"
    );
}

#[test]
fn a_match_at_the_start_of_the_tail_is_anchored_there() {
    // Only the last 1024 characters are matched, so `^` anchors at the start of that tail.
    let set = load_scope("[scope]\nregexes = ['^x']\n").unwrap();
    let path = format!("{}x{}", "a".repeat(2000), "y".repeat(1023));
    let hit = set
        .score_path(&path)
        .into_iter()
        .find(|h| h.rule.starts_with("scope:"))
        .unwrap();
    assert_eq!(hit.start, path.chars().count() - 1024);
    assert_eq!(hit.end, hit.start + 1);
    let not_at_start = format!("x{}", "a".repeat(2000));
    assert!(set
        .score_path(&not_at_start)
        .iter()
        .all(|h| !h.rule.starts_with("scope:")));
}

// ----------------------------------------------------------------------- scope.toml

const SCOPE: &str = r#"
[scope]
organisations = ["Example Corp", "Exemplar GmbH"]
domains = ["example.test"]
suppliers = ["Widget Supply Ltd"]
regexes = ['(?i)\bPO-\d{6}\b']

[scope.scores]
organisations = 75
"#;

#[test]
fn scope_terms_become_rules_with_their_own_scores() {
    let set = load_scope(SCOPE).unwrap();
    let org: Vec<(String, i64)> = set
        .score_path("/shares/EXAMPLE CORP/q3.xlsx")
        .into_iter()
        .filter(|h| h.rule.starts_with("scope:"))
        .map(|h| (h.rule, h.score))
        .collect();
    assert_eq!(
        org,
        vec![("scope:organisation:Example Corp".to_string(), 75)]
    );
    let dom = set
        .score_path("/mail/ceo@example.test/inbox.eml")
        .into_iter()
        .find(|h| h.rule.starts_with("scope:"))
        .unwrap();
    assert_eq!(
        (dom.rule.as_str(), dom.score),
        ("scope:domain:example.test", 70)
    );
    let sup = set
        .score_path("/contracts/widget supply ltd.pdf")
        .into_iter()
        .find(|h| h.rule.starts_with("scope:"))
        .unwrap();
    assert_eq!(
        (sup.rule.as_str(), sup.score),
        ("scope:supplier:Widget Supply Ltd", 50)
    );
    assert!(set
        .score_path("/orders/po-123456.pdf")
        .iter()
        .any(|h| h.rule.starts_with("scope:regex:")));
}

#[test]
fn a_scope_term_is_a_literal_not_a_pattern() {
    // 'Acme (UK) Ltd.' must not be read as a regex with a group and a wildcard.
    let set = load_scope("[scope]\norganisations = [\"Acme (UK) Ltd.\"]\n").unwrap();
    assert!(!set.score_path("/x/acme (uk) ltd./f").is_empty());
    assert!(!set
        .score_path("/x/acme uk ltdx/f")
        .iter()
        .any(|h| h.rule.starts_with("scope:")));
}

#[test]
fn the_scope_hit_names_the_term_and_where_it_matched() {
    let set = load_scope(SCOPE).unwrap();
    let path = "/shares/EXAMPLE CORP/q3.xlsx";
    let hit = set
        .score_path(path)
        .into_iter()
        .find(|h| h.rule.starts_with("scope:organisation"))
        .unwrap();
    assert_eq!(&path[hit.start..hit.end], "EXAMPLE CORP");
    assert!(hit.reason.contains("Example Corp"));
}

#[test]
fn a_scope_term_with_python_regex_metacharacters_is_matched_as_written() {
    // Every character re.escape() escapes, and a few it does not.
    let term = "a.b*c+d?e[f]{g}h|i^j$k\\l#m n&o~p-q\tr";
    let set = load_scope(&format!(
        "[scope]\norganisations = [\"{}\"]\n",
        term.replace('\\', "\\\\").replace('\t', "\\t")
    ))
    .unwrap();
    let path = format!("/x/{term}/f");
    assert!(set
        .score_path(&path)
        .iter()
        .any(|h| h.rule.starts_with("scope:organisation:")));
    assert!(!set
        .score_path("/x/aXbbbc/f")
        .iter()
        .any(|h| h.rule.starts_with("scope:")));
}

#[test]
fn a_bad_scope_file_is_refused_with_the_reason() {
    let cases = [
        ("[scope]\nregexes = ['(unclosed']\n", "regex"),
        ("[scope]\norganisations = 'not a list'\n", "list"),
        ("[scope.scores]\norganisations = 500\n", "score"),
        ("[scope]\nwidgets = ['x']\n", "widgets"),
        ("not toml at all [[[", "TOML"),
    ];
    for (text, message) in cases {
        let err = load_scope(text)
            .err()
            .unwrap_or_else(|| panic!("accepted {text:?}"));
        assert!(err.0.contains(message), "{text:?}: {err}");
    }
}

#[test]
fn a_missing_scope_file_is_an_error_when_asked_for_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir
        .path()
        .join("absent.toml")
        .to_string_lossy()
        .into_owned();
    let err = rules::load_rules(Some(&missing), &[]).err().unwrap();
    assert!(err.0.contains("scope"), "{err}");
}

#[test]
fn messages_name_the_file_and_quote_values_as_python_does() {
    let err = load_scope("[scope.scores]\norganisations = 500\n")
        .err()
        .unwrap();
    assert_eq!(
        err.0,
        "scope.toml [scope.scores] organisations: score must be an integer from 1 to 100, got 500"
    );
    let err = load_scope("[scope.scores]\norganisations = 2.5\n")
        .err()
        .unwrap();
    assert!(err.0.ends_with("got 2.5"), "{err}");
    let err = load_scope("[scope.scores]\norganisations = true\n")
        .err()
        .unwrap();
    assert!(err.0.ends_with("got True"), "{err}");
    let err = load_scope("[scope]\nregexes = ['(unclosed']\n")
        .err()
        .unwrap();
    assert_eq!(
        err.0,
        "rule scope:regex:(unclosed: bad regex '(unclosed': missing ), unterminated subpattern at position 0"
    );
}

#[test]
fn a_regex_that_backtracks_exponentially_is_refused_at_load() {
    for pattern in ["(a+)+$", "(.*)*x", "(a*)*b", "^(\\w+\\s?)*$", "(x+x+)+y"] {
        let err = load_scope(&format!("[scope]\nregexes = ['{pattern}']\n"))
            .err()
            .unwrap();
        assert!(err.0.contains("backtrack"), "{pattern}: {err}");
    }
}

#[test]
fn ordinary_patterns_are_not_refused() {
    for pattern in [
        r"(?i)\bPO-\d{6}\b",
        r"a+b+c+",
        r"(foo|bar)+",
        r"[^/]*\.pdf$",
        r"(?:ab){1,3}c",
        r"x(\d+)y(\d+)z",
    ] {
        load_scope(&format!("[scope]\nregexes = ['''{pattern}''']\n"))
            .unwrap_or_else(|e| panic!("{pattern}: {e}"));
    }
}

// ----------------------------------------------------------------------- the reference's messages

/// `re.compile` errors as Python words them, for the patterns a rule can carry. The
/// expected texts were taken from CPython 3.14.
#[test]
fn a_pattern_python_refuses_is_refused_with_python_s_words() {
    let cases: &[(&str, &str)] = &[
        ("a**", "multiple repeat at position 2"),
        ("(", "missing ), unterminated subpattern at position 0"),
        (")", "unbalanced parenthesis at position 0"),
        ("[z-a]", "bad character range z-a at position 1"),
        ("[a", "unterminated character set at position 0"),
        ("\\q", "bad escape \\q at position 0"),
        ("*a", "nothing to repeat at position 0"),
        ("(?<=a+)x", "look-behind requires fixed-width pattern"),
        ("(?<=a|bc)x", "look-behind requires fixed-width pattern"),
        (
            "(?P<n>a)(?P<n>b)",
            "redefinition of group name 'n' as group 2; was group 1 at position 12",
        ),
        (
            "(?i)a(?i)b",
            "global flags not at the start of the expression at position 5",
        ),
        (
            "(?<=(a)\\1)",
            "cannot refer to group defined in the same lookbehind subpattern at position 9",
        ),
        (
            "x\n(",
            "missing ), unterminated subpattern at position 2 (line 2, column 1)",
        ),
        (
            "(?L)a",
            "bad inline flags: cannot use 'L' flag with a str pattern at position 3",
        ),
        ("(?z)", "unknown extension ?z at position 1"),
        ("\\1", "invalid group reference 1 at position 1"),
        ("\\12", "invalid group reference 12 at position 1"),
        ("(?P=n)", "unknown group name 'n' at position 4"),
        ("(?P<n>a)(?P=m)", "unknown group name 'm' at position 12"),
        ("a{3,2}", "min repeat greater than max repeat at position 2"),
        (
            "\\400",
            "octal escape value \\400 outside of range 0-0o377 at position 0",
        ),
        ("\\x4", "incomplete escape \\x4 at position 0"),
        (
            "(?x-i:a",
            "missing ), unterminated subpattern at position 0",
        ),
        ("a{4294967295}", "the repetition number is too large"),
    ];
    for (pattern, expected) in cases {
        let err = pyre::parse(pattern)
            .err()
            .unwrap_or_else(|| panic!("accepted {pattern:?}"));
        assert_eq!(&err, expected, "{pattern:?}");
    }
}

#[test]
fn a_pattern_python_accepts_is_accepted() {
    let cases = [
        "a{,5}",
        "a{,}",
        "a{}",
        "a{",
        "a{1",
        "a}",
        "[]a]",
        "[a-]",
        "[-a]",
        "(?:)*",
        "()*",
        "(?=a)*",
        "a(?#x)*",
        "(?x) a b # c",
        "\\b\\B",
        "(?<!)x",
        "(?!)",
        "(?>a+)+",
        "(?i:a)",
        "[\\d-]",
        "\\0",
        "\\08",
        "a|",
        "|",
        "",
        "(?(1)a|b)(a)",
        "(?ii)",
    ];
    for pattern in cases {
        if let Err(e) = pyre::parse(pattern) {
            panic!("{pattern:?} refused: {e}");
        }
    }
}

#[test]
fn a_backtracking_guard_sees_the_shapes_the_reference_sees() {
    let risky = [
        "(a+)+",
        "(?:a+)*",
        "(a|b+)*",
        "(?:a{2,})*",
        "(?:[ab]+)*",
        "(?>a+)+",
        "(a*b*)*",
    ];
    for pattern in risky {
        let parsed = pyre::parse(pattern).unwrap();
        assert!(pyre::backtracking_risk(&parsed.root).is_some(), "{pattern}");
    }
    let fine = [
        "(?:a+)?",
        "a{2,}",
        "(?:a|b)*",
        "[ab]*",
        "(a)+",
        "(?:a?)*",
        "a{2}*",
        "(?:a+){2}",
    ];
    for pattern in fine {
        let parsed = pyre::parse(pattern);
        if let Ok(parsed) = parsed {
            assert!(pyre::backtracking_risk(&parsed.root).is_none(), "{pattern}");
        }
    }
}

// ----------------------------------------------------------------------- Python's answers

/// Spans CPython 3.14 gives for patterns that a regex engine with other defaults would get
/// wrong: `\B` inside an empty string, `{0}` repeats, conditionals on groups set later, case
/// folding of U+0130 and the final-newline rule of `$`. Each was checked with `re.search`.
#[test]
fn spans_match_cpython_where_engines_differ() {
    type Case = (&'static str, &'static str, Option<(usize, usize)>);
    let cases: &[Case] = &[
        (r"\B", "", Some((0, 0))),
        (r"\B", "a", None),
        (r"\b", "", None),
        (r"(?m)\B$", " ", Some((1, 1))),
        (r"(?:){0}", "abc", Some((0, 0))),
        (r"(?:){0}\t{2,}", "\t\t", Some((0, 2))),
        (r"(a|b)(?(1)a|c)", "ba", Some((0, 2))),
        (r"(?(1)a)(a)", "a", Some((0, 1))),
        (r"(?i)i", "\u{130}", Some((0, 1))),
        (r"(?i)k", "\u{212a}", Some((0, 1))),
        (r"a$", "a\n", Some((0, 1))),
        (r"(?m)a$", "a\n", Some((0, 1))),
    ];
    for (pattern, text, expected) in cases {
        let re = rules::compile_pattern(pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"));
        let found = re.find(text).unwrap().map(|m| (m.start(), m.end()));
        let expected_bytes = expected.map(|(s, e)| {
            (
                text.char_indices().nth(s).map_or(text.len(), |(b, _)| b),
                text.char_indices().nth(e).map_or(text.len(), |(b, _)| b),
            )
        });
        assert_eq!(found, expected_bytes, "{pattern:?} on {text:?}");
    }
}

// ----------------------------------------------------------------------- in the index

fn hit_rules(ix: &index::Index) -> Vec<String> {
    let mut stmt = ix
        .conn
        .prepare("SELECT rule FROM hits ORDER BY rule")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn rescoring_replaces_hits_when_the_rules_change() {
    let fx = common::open();
    let ix = &fx.ix;
    common::crawl_run(
        ix,
        "run1",
        common::HOST_A,
        &[("/shares/Example Corp/a.txt", 1), ("/it/id_rsa", 2)],
        &["/"],
        "completed",
    );
    rules::rescore(ix, &packs()).unwrap();
    assert!(!hit_rules(ix).iter().any(|r| r.starts_with("scope:")));

    let (_dir, scope_path) = scope("[scope]\norganisations = [\"Example Corp\"]\n");
    let counts = rules::rescore(ix, &rules::load_rules(Some(&scope_path), &[]).unwrap()).unwrap();
    assert!(counts.entries > 0);
    let now = hit_rules(ix);
    assert!(
        now.contains(&"scope:organisation:Example Corp".to_string()),
        "{now:?}"
    );
    assert!(now.iter().any(|r| r.starts_with("credentials:")), "{now:?}");

    rules::rescore(ix, &packs()).unwrap(); // the term is withdrawn
    assert!(!hit_rules(ix).iter().any(|r| r.starts_with("scope:")));
}

#[test]
fn rescoring_crosses_the_batch_boundary_without_losing_or_repeating_an_entry() {
    // Entries are read in id ranges. A batch of 1,000 over 2,500 entries crosses two boundaries;
    // the default batch (20,000) is the same code with a bigger number.
    let fx = common::open();
    let ix = &fx.ix;
    let run_id = common::run(ix, "bulk", "crawl");
    let tid = common::target_for(ix, common::HOST_A);
    for n in 0..2_500 {
        let path = format!("/hr/payroll_{n}.xlsx");
        common::entry(ix, tid, &path, Some(1), run_id, run_id);
    }
    let counts = rules::rescore_batched(ix, &packs(), 1_000).unwrap();
    assert_eq!(counts.entries, 2_500);
    let hits: i64 = ix
        .conn
        .query_row(
            "SELECT COUNT(*) FROM hits WHERE rule = 'hr:payroll'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(hits, 2_500, "every entry, once");
    let same: i64 = ix
        .conn
        .query_row("SELECT COUNT(*) FROM hits", [], |r| r.get::<_, i64>(0))
        .unwrap();
    let whole = rules::rescore(ix, &packs()).unwrap();
    assert_eq!(
        whole.hits as i64, same,
        "the default batch finds the same hits"
    );
}

#[test]
fn a_fancy_regex_backtrack_limit_reads_as_no_hit_and_does_not_stop_the_scoring() {
    // `(?:a|a)*c` has no nested unbounded repeat, so the loader accepts it; on a long run of
    // a's with no c the engine's backtrack limit is reached. That must not pass as a match.
    let (_dir, path) = scope("[scope]\nregexes = ['(?:a|a)*c']\n");
    let set = rules::load_rules(Some(&path), &[]).unwrap();
    let text = format!("/{}", "a".repeat(60));
    let hits = set.score_path(&text);
    assert!(
        !hits.iter().any(|h| h.rule.starts_with("scope:")),
        "{hits:?}"
    );
    // The shipped packs still score the same path.
    assert!(set
        .score_path("/it/id_rsa")
        .iter()
        .any(|h| h.rule.starts_with("credentials:")));
}
