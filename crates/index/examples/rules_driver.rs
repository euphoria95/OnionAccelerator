//! The Rust side of parity/rules_parity.sh: scores paths and checks patterns, and
//! prints the same JSON the reference's driver (parity/rules_driver.py) prints.
//!
//!   rules_driver paths <file> [scope]  JSON array of paths -> per path, its hits
//!   rules_driver patterns <file>  JSON array of cases  -> per case, its verdict
//!   rules_driver translate <file> JSON array of patterns -> each one's fancy-regex text
//!
//! Reads the built-in packs only: the parity run's paths and patterns are the reference's.

use index::rules::{self, pyre};
use serde_json::{json, Value};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (mode, file) = match (args.get(1), args.get(2)) {
        (Some(m), Some(f)) => (m.as_str(), f.as_str()),
        _ => {
            eprintln!("usage: rules_driver paths|patterns <file.json>");
            std::process::exit(2);
        }
    };
    let text = std::fs::read_to_string(file).expect("reading the input");
    let input: Vec<Value> = serde_json::from_str(&text).expect("input is a JSON array");
    let out: Vec<Value> = match mode {
        "paths" => {
            let scope = args.get(3).map(String::as_str);
            let set = rules::load_rules(scope, &[]).expect("the packs and the scope load");
            input
                .iter()
                .map(|p| {
                    let path = p.as_str().expect("a path is a string");
                    let hits: Vec<Value> = set
                        .score_path(path)
                        .into_iter()
                        .map(|h| json!([h.rule, h.score, h.reason, h.start, h.end]))
                        .collect();
                    Value::Array(hits)
                })
                .collect()
        }
        "patterns" => input.iter().map(check).collect(),
        "translate" => input
            .iter()
            .map(|p| {
                let pattern = p.as_str().expect("a pattern string");
                let text = match pyre::parse(pattern) {
                    Ok(parsed) => pyre::translate(&parsed),
                    Err(e) => format!("error: {e}"),
                };
                Value::String(text)
            })
            .collect(),
        _ => panic!("unknown mode {mode}"),
    };
    println!("{}", serde_json::to_string(&out).unwrap());
}

/// One case: `{"pattern": ..., "texts": [...]}`. The verdict is the compile error, or the
/// backtracking risk, and then the first match of the pattern in each text.
fn check(case: &Value) -> Value {
    let pattern = case["pattern"].as_str().expect("a pattern string");
    let parsed = match pyre::parse(pattern) {
        Ok(p) => p,
        Err(e) => return json!({"error": e}),
    };
    let risk = pyre::backtracking_risk(&parsed.root);
    let regex = match rules::compile_pattern(pattern) {
        Ok(r) => r,
        Err(e) => return json!({"error": format!("translation: {e}")}),
    };
    // A pattern the plain engine cannot build is tried on every path, so it loses nothing.
    let sieve = regex::Regex::new(&pyre::sieve(&parsed)).ok();
    let matches: Vec<Value> = case["texts"]
        .as_array()
        .expect("texts")
        .iter()
        .map(|t| {
            let text = t.as_str().expect("a text string");
            match regex.find(text) {
                Ok(Some(_)) if sieve.as_ref().is_some_and(|s| !s.is_match(text)) => {
                    json!({"sieve": "stopped a text the pattern matches"})
                }
                Ok(Some(m)) => {
                    let s = text[..m.start()].chars().count();
                    let e = s + text[m.start()..m.end()].chars().count();
                    json!([s, e])
                }
                Ok(None) => Value::Null,
                Err(e) => json!({"engine": e.to_string()}),
            }
        })
        .collect();
    json!({"error": null, "risk": risk, "matches": matches})
}
