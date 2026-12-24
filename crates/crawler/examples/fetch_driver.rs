//! The port's side of the fetcher's parity check: the same cases as `parity/fetch_driver.py`,
//! each fetched with the Rust `Fetcher`, one JSON line per case.
//!
//!   fetch_driver <base-url> <cases.tsv>
//!
//! A case line is `METHOD<TAB>PATH<TAB>BODY`, with `-` for no body and `\n` for a newline in
//! one. The timeouts and the page cap are fixed here and in the Python driver alike, so a
//! difference in what a case shows is a difference in the code, not in the settings.

use crawler::fetcher::Fetcher;
use crawler::job::Job;
use crawler::listing::PageRequest;
use crawler::proxypool::{CrawlPool, PoolOptions};
use serde_json::{json, Value};
use std::process::exit;
use std::time::Duration;

const UA: &str = "Mozilla/5.0 (fetch parity)";
const MAX_PAGE_BYTES: usize = 65_536;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: fetch_driver <base-url> <cases.tsv>");
        exit(2);
    }
    let base = args[1].trim_end_matches('/').to_string();
    let text = match std::fs::read_to_string(&args[2]) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("fetch_driver: cannot read {}: {err}", args[2]);
            exit(1);
        }
    };
    let options = PoolOptions {
        endpoints: vec!["127.0.0.1:19050".into()],
        circuits_per_endpoint: 1,
        user_agents: vec![UA.into()],
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(2),
        total_timeout: Duration::from_secs(3),
        direct: true,
    };
    let pool = match CrawlPool::create(options) {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("fetch_driver: {err}");
            exit(1);
        }
    };
    let fetcher = Fetcher::new(pool, MAX_PAGE_BYTES);

    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let method = parts.next().unwrap_or("GET");
        let path = parts.next().unwrap_or("/");
        let body = parts.next().unwrap_or("-");
        let url = format!("{base}{path}");
        let request = PageRequest {
            method: method.to_string(),
            body: (body != "-").then(|| body.replace("\\n", "\n")),
            ..PageRequest::get(&url)
        };
        let job = Job {
            request: Some(request),
            ..Job::new(&url, 0)
        };
        let result = match fetcher.fetch(&job, None) {
            Ok(result) => result,
            Err(err) => {
                eprintln!("fetch_driver: {err}");
                exit(1);
            }
        };
        let headers: Vec<Value> = result
            .headers
            .iter()
            .map(|(name, value)| json!([name.to_ascii_lowercase(), value]))
            .collect();
        println!(
            "{}",
            json!({
                "case": index,
                "method": method,
                "path": path,
                "verdict": result.verdict.value(),
                "status": result.status,
                "final_url": result.final_url,
                "content_type": result.content_type,
                "bytes": result.nbytes,
                "retry_after": result.retry_after.map(|s| s.round() as i64),
                "body": result.body,
                "headers": headers,
                "error": result.error,
            })
        );
    }
}
