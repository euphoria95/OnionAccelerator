//! Reading the index: search, the word splitting that makes a typed path searchable, and the
//! best hits. Expected values are the reference's (index/query.py, run on CPython 3.14).

mod common;

use common::{entry, finish, hit, open, run, run_target, target, version};
use index::query::{self, QueryError};

/// A small index: two hosts, a few paths, a few hits.
fn sample() -> common::Fixture {
    let fx = open();
    let ix = &fx.ix;
    let r1 = run(ix, "job-1", "crawl");
    let r2 = run(ix, "job-2", "crawl");
    finish(ix, r2, "2026-01-02T00:00:00Z", "completed");
    let a = target(
        ix,
        "a.test",
        Some("Alpha"),
        Some("grp-1"),
        Some("Example Corp"),
    );
    let b = target(ix, "b.test", None, None, None);
    run_target(ix, r1, a);
    run_target(ix, r2, a);
    run_target(ix, r1, b);
    let payroll = entry(ix, a, "/Backups/Payroll_2024.xlsx", Some(10), r1, r2);
    version(ix, payroll, r1, Some(10), r1);
    version(ix, payroll, r2, Some(10), r2);
    let holiday = entry(ix, a, "/Backups/holiday.jpg", Some(2), r1, r2);
    let key = entry(ix, b, "/it/keys/id_rsa", None, r1, r1);
    let mail = entry(ix, b, "/mail/Payroll mail.pst", Some(99), r1, r1);
    hit(ix, payroll, "hr:payroll", 70, "payroll file", Some((9, 16)));
    hit(ix, payroll, "finance:x", 55, "other", Some((0, 1)));
    hit(ix, key, "credentials:ssh", 90, "a key", Some((9, 15)));
    hit(ix, mail, "mail:pst", 40, "a mailbox", None);
    let _ = holiday;
    fx
}

fn paths(rows: &[query::EntryRow]) -> Vec<String> {
    rows.iter().map(|r| r.path.clone()).collect()
}

#[test]
fn a_typed_path_is_read_as_the_words_the_index_stores() {
    let cases = [
        (
            "/Backups/Payroll_2024.xlsx",
            r#""Backups" "Payroll" "2024" "xlsx""#,
        ),
        ("pay*", r#""pay"*"#),
        ("///---", ""),
        ("", ""),
        ("\"payroll", r#""payroll""#),
        ("payroll;", r#""payroll""#),
        ("Payroll-2024", r#""Payroll" "2024""#),
        ("  PAYROLL  ", r#""PAYROLL""#),
        (
            "\u{928}\u{92e}\u{938}\u{94d}\u{924}\u{947}_test",
            "\"\u{928}\u{92e}\u{938}\" \"\u{924}\" \"test\"",
        ),
        ("a**", r#""a"*"#),
        ("a*b*", r#""a"* "b"*"#),
        ("x\u{301}y", r#""x" "y""#),
        ("\u{1c5}\u{345}z", r#""ǅ" "z""#),
        ("\u{2028}payroll\u{3000}mail\u{1c}", r#""payroll" "mail""#),
    ];
    for (typed, expected) in cases {
        assert_eq!(query::plain_query(typed), expected, "{typed:?}");
    }
}

#[test]
fn a_search_finds_words_and_prefixes() {
    let fx = sample();
    let ix = &fx.ix;
    assert_eq!(
        paths(&query::search(ix, "payroll", 1000, None, false).unwrap()),
        vec!["/Backups/Payroll_2024.xlsx", "/mail/Payroll mail.pst"]
    );
    assert_eq!(
        paths(&query::search(ix, "pay*", 1000, None, false).unwrap()),
        vec!["/Backups/Payroll_2024.xlsx", "/mail/Payroll mail.pst"]
    );
    assert!(query::search(ix, "nothing-matches-this", 1000, None, false)
        .unwrap()
        .is_empty());
}

#[test]
fn a_typed_path_finds_the_entry_it_names() {
    let fx = sample();
    for typed in [
        "/Backups/payroll",
        "payroll_2024.xlsx",
        "backups/payroll",
        "Payroll-2024",
        "  PAYROLL  ",
        "payroll;",
        "\"payroll",
    ] {
        let found = query::search(&fx.ix, typed, 1000, None, false).unwrap();
        assert!(
            paths(&found).contains(&"/Backups/Payroll_2024.xlsx".to_string()),
            "{typed:?}"
        );
    }
}

#[test]
fn a_search_with_no_words_finds_nothing_and_does_not_error() {
    let fx = sample();
    assert!(query::search(&fx.ix, "///---", 1000, None, false)
        .unwrap()
        .is_empty());
    assert!(query::search(&fx.ix, "", 1000, None, false)
        .unwrap()
        .is_empty());
    // Whitespace the reference's str.strip() removes, including the 0x1c separator.
    assert!(query::search(&fx.ix, "\u{1c}\u{2028}", 1000, None, true)
        .unwrap()
        .is_empty());
}

#[test]
fn a_raw_fts_query_is_available_and_a_malformed_one_is_an_error() {
    let fx = sample();
    let found = query::search(&fx.ix, "payroll OR keys", 1000, None, true).unwrap();
    assert_eq!(
        paths(&found),
        vec![
            "/Backups/Payroll_2024.xlsx",
            "/it/keys/id_rsa",
            "/mail/Payroll mail.pst"
        ]
    );
    match query::search(&fx.ix, "\"unterminated", 1000, None, true) {
        Err(QueryError::Cannot(message)) => assert_eq!(message, "unterminated string"),
        other => panic!("expected a search error, got {other:?}"),
    }
    match query::search(&fx.ix, "payroll OR", 1000, None, true) {
        Err(e) => assert_eq!(
            e.to_string(),
            "cannot run that search (fts5: syntax error near \"\")"
        ),
        Ok(rows) => panic!("accepted a broken query: {rows:?}"),
    }
}

#[test]
fn an_empty_host_is_no_filter_and_a_host_narrows_the_search() {
    let fx = sample();
    let all = query::search(&fx.ix, "payroll", 1000, Some(""), false).unwrap();
    assert_eq!(
        all.len(),
        2,
        "an empty host means every host, as in the reference"
    );
    let only_b = query::search(&fx.ix, "payroll", 1000, Some("b.test"), false).unwrap();
    assert_eq!(paths(&only_b), vec!["/mail/Payroll mail.pst"]);
}

#[test]
fn a_search_returns_the_row_fields_the_reference_returns() {
    let fx = sample();
    let row = &query::search(&fx.ix, "payroll_2024", 1000, Some("a.test"), false).unwrap()[0];
    assert_eq!(row.host, "a.test");
    assert_eq!(row.size, Some(10));
    assert_eq!(row.kind, "file");
    assert_eq!(row.source, "crawl");
    assert_eq!(row.url, None);
    assert_eq!(row.first_run, "job-1");
    assert_eq!(row.last_run, "job-2");
    assert_eq!(row.label.as_deref(), Some("Alpha"));
    assert_eq!(row.group.as_deref(), Some("grp-1"));
    assert_eq!(row.victim.as_deref(), Some("Example Corp"));
}

#[test]
fn a_search_is_in_entry_order_and_limited() {
    let fx = sample();
    let ids: Vec<i64> = query::search(&fx.ix, "backups OR payroll OR mail OR it", 1000, None, true)
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted);
    assert_eq!(
        query::search(&fx.ix, "payroll", 1, None, false)
            .unwrap()
            .len(),
        1
    );
    assert!(query::search(&fx.ix, "payroll", 0, None, false)
        .unwrap()
        .is_empty());
}

#[test]
fn top_hits_rank_by_best_score_and_carry_every_hit() {
    let fx = sample();
    let top = query::top_hits(&fx.ix, 1, 100, None).unwrap();
    let paths: Vec<&str> = top.iter().map(|t| t.entry.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "/it/keys/id_rsa",
            "/Backups/Payroll_2024.xlsx",
            "/mail/Payroll mail.pst"
        ]
    );
    assert_eq!(top[0].score, 90);
    assert_eq!(top[1].score, 70);
    assert_eq!(
        top[1]
            .hits
            .iter()
            .map(|h| h.rule.as_str())
            .collect::<Vec<_>>(),
        vec!["hr:payroll", "finance:x"],
        "hits are best first"
    );
    assert_eq!(top[1].hits[0].span, (Some(9), Some(16)));
    assert_eq!(
        top[2].hits[0].span,
        (None, None),
        "a hit with no span keeps none"
    );
    assert_eq!(
        top[0].score,
        top[0].hits.iter().map(|h| h.score).max().unwrap()
    );
}

#[test]
fn top_hits_honour_min_score_host_and_limit_zero_means_all() {
    let fx = sample();
    assert_eq!(query::top_hits(&fx.ix, 60, 100, None).unwrap().len(), 2);
    let only_b = query::top_hits(&fx.ix, 1, 100, Some("b.test")).unwrap();
    assert_eq!(only_b.len(), 2);
    assert!(only_b.iter().all(|t| t.entry.host == "b.test"));
    assert_eq!(query::top_hits(&fx.ix, 1, 1, None).unwrap().len(), 1);
    assert_eq!(
        query::top_hits(&fx.ix, 1, 0, None).unwrap().len(),
        3,
        "limit 0 is no limit"
    );
    assert_eq!(
        query::top_hits(&fx.ix, 1, 100, Some("")).unwrap().len(),
        3,
        "empty host is no filter"
    );
}

#[test]
fn hits_for_gives_every_id_a_list_even_past_the_chunk_size() {
    let fx = open();
    let ix = &fx.ix;
    let r = run(ix, "job", "crawl");
    let t = target(ix, "h.test", None, None, None);
    let mut ids = Vec::new();
    for n in 0..1200 {
        let id = entry(ix, t, &format!("/d/f{n}.txt"), None, r, r);
        if n % 3 == 0 {
            hit(ix, id, "r:one", 10 + (n % 7) as i64, "x", None);
        }
        ids.push(id);
    }
    let by_id = query::hits_for(ix, &ids).unwrap();
    assert_eq!(by_id.len(), ids.len(), "every id has a key");
    for (n, id) in ids.iter().enumerate() {
        assert_eq!(by_id[id].len(), usize::from(n % 3 == 0), "entry {n}");
    }
}
