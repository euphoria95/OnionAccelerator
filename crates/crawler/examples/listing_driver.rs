//! The port's side of the listing-layer corpus: the same CASES_JSON as
//! `parity/listing_driver.py`, the same one JSON line per case.

use crawler::listing::detect::{rank, render};
use crawler::listing::{Entry, Listing, ListingEngine, Page, PageRequest};
use crawler::parse_index;
use serde_json::{json, Value};

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

fn request(r: Option<&PageRequest>) -> Value {
    let Some(r) = r else { return Value::Null };
    json!({"url": r.url, "method": r.method,
           "headers": r.headers.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
           "body": r.body, "path": r.path, "profile": r.profile, "endpoint": r.endpoint,
           "identity": r.identity()})
}

fn entry(e: &Entry) -> Value {
    let mut rec = e.as_record();
    rec.insert("fetch_url".into(), json!(e.fetch_url()));
    rec.insert("request".into(), request(e.request.as_ref()));
    rec.insert(
        "listing_request".into(),
        request(Some(&e.listing_request())),
    );
    Value::Object(rec)
}

fn listing(l: &Listing) -> Value {
    json!({"base_url": l.base_url, "is_index": l.is_index, "confidence": round6(l.confidence),
           "title": l.title, "generator": l.generator, "profile": l.profile,
           "expandable": l.expandable,
           "more": l.more.iter().map(|m| request(Some(m))).collect::<Vec<_>>(),
           "directories": l.directories.iter().map(entry).collect::<Vec<_>>(),
           "files": l.files.iter().map(entry).collect::<Vec<_>>()})
}

fn error(e: &str) -> Value {
    json!({"error": e.split(':').next().unwrap_or(e)})
}

fn page_of(case: &Value, body: &str) -> Page {
    let url = case["url"].as_str().unwrap();
    let headers = case["headers"]
        .as_object()
        .map(|h| {
            h.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                .collect()
        })
        .unwrap_or_default();
    Page::new(url, body)
        .with_status(case["status"].as_u64().unwrap_or(200) as u16)
        .with_content_type(case["content_type"].as_str().unwrap_or(""))
        .with_headers(headers)
        .with_request(PageRequest::get(url))
}

fn main() {
    let path = std::env::args().nth(1).expect("CASES_JSON");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for case in &cases {
        let file = case["file"].as_str().unwrap();
        let body = std::fs::read_to_string(file).unwrap();
        let url = case["url"].as_str().unwrap();
        let engine = ListingEngine::build(None, &[], false).unwrap();
        let name = std::path::Path::new(file)
            .file_name()
            .unwrap()
            .to_string_lossy();
        let mut out = serde_json::Map::new();
        out.insert("case".into(), json!(format!("{name} @ {url}")));
        let ranked = engine.rank(&page_of(case, &body));
        out.insert(
            "rank".into(),
            json!(ranked
                .iter()
                .map(|(s, p)| json!([round6(*s), p.name]))
                .collect::<Vec<_>>()),
        );
        out.insert(
            "chosen".into(),
            json!(engine.profile_for(&page_of(case, &body)).name),
        );
        let mut reads = serde_json::Map::new();
        for profile in &engine.profiles {
            let v = match engine.parse(&page_of(case, &body), Some(profile)) {
                Ok(l) => listing(&l),
                Err(e) => error(&e),
            };
            reads.insert(profile.name.clone(), v);
        }
        out.insert("reads".into(), Value::Object(reads));
        let ct = case["content_type"].as_str().unwrap_or("");
        out.insert(
            "parse_index".into(),
            match parse_index(&body, url, ct, false) {
                Ok(l) => listing(&l),
                Err(e) => error(&e),
            },
        );
        let page = page_of(case, &body);
        let findings = rank(&engine, &page);
        out.insert("detect".into(), json!(render(&findings, url, "")));
        println!("{}", serde_json::to_string(&Value::Object(out)).unwrap());
    }
}
