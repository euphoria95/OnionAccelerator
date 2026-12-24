//! Every answer in vectors.json came from CPython's urllib.parse (see make_vectors.py).

use pycompat::*;
use serde_json::Value;

fn vectors() -> Value {
    serde_json::from_str(include_str!("vectors.json")).expect("vectors.json")
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

fn opt(v: &Value) -> Option<String> {
    v.as_str().map(String::from)
}

#[test]
fn urlsplit_matches_cpython() {
    for case in vectors()["split"].as_array().unwrap() {
        let url = s(&case["url"]);
        let got = urlsplit(url);
        let Some(ok) = case.get("ok") else {
            let err = got.expect_err(url);
            assert_eq!(err.0, s(&case["err"]), "{url:?}");
            continue;
        };
        let r = got.unwrap_or_else(|e| panic!("{url:?}: {e}"));
        let parts: Vec<&str> = ok["parts"].as_array().unwrap().iter().map(s).collect();
        assert_eq!(
            [&r.scheme, &r.netloc, &r.path, &r.query, &r.fragment].map(|x| x.as_str()),
            parts.as_slice(),
            "{url:?}"
        );
        assert_eq!(r.hostname(), opt(&ok["hostname"]), "hostname {url:?}");
        assert_eq!(
            r.username().map(String::from),
            opt(&ok["username"]),
            "{url:?}"
        );
        assert_eq!(
            r.password().map(String::from),
            opt(&ok["password"]),
            "{url:?}"
        );
        assert_eq!(r.geturl(), s(&ok["geturl"]), "geturl {url:?}");
        match ok.get("port_err") {
            Some(e) => assert_eq!(r.port().unwrap_err().0, s(e), "{url:?}"),
            None => assert_eq!(
                r.port().unwrap().map(u64::from),
                ok["port"].as_u64(),
                "port {url:?}"
            ),
        }
        let (parsed, params) = urlparse_path(url).unwrap();
        assert_eq!(parsed.path, s(&ok["parse_path"]), "urlparse path {url:?}");
        assert_eq!(params, s(&ok["params"]), "urlparse params {url:?}");
    }
}

#[test]
fn urljoin_matches_cpython() {
    for case in vectors()["join"].as_array().unwrap() {
        let (base, reference) = (s(&case["base"]), s(&case["ref"]));
        match case.get("ok") {
            Some(ok) => assert_eq!(
                urljoin(base, reference).unwrap(),
                s(ok),
                "urljoin({base:?}, {reference:?})"
            ),
            None => assert!(urljoin(base, reference).is_err()),
        }
    }
}

#[test]
fn urldefrag_and_urlunsplit_match_cpython() {
    for case in vectors()["defrag"].as_array().unwrap() {
        let url = s(&case["url"]);
        if let Some(ok) = case.get("ok") {
            let (u, f) = urldefrag(url).unwrap();
            assert_eq!([u.as_str(), f.as_str()], [s(&ok[0]), s(&ok[1])], "{url:?}");
        }
    }
    for case in vectors()["unsplit"].as_array().unwrap() {
        let p: Vec<&str> = case["parts"].as_array().unwrap().iter().map(s).collect();
        assert_eq!(
            urlunsplit(p[0], p[1], p[2], p[3], p[4]),
            s(&case["out"]),
            "{p:?}"
        );
    }
}

#[test]
fn quoting_matches_cpython() {
    for case in vectors()["unquote"].as_array().unwrap() {
        let q = s(&case["s"]);
        assert_eq!(unquote(q), s(&case["unquote"]), "unquote {q:?}");
        assert_eq!(
            unquote_plus(q),
            s(&case["unquote_plus"]),
            "unquote_plus {q:?}"
        );
    }
    for case in vectors()["quote"].as_array().unwrap() {
        let q = s(&case["s"]);
        assert_eq!(quote(q, "/"), s(&case["slash"]), "quote {q:?}");
        assert_eq!(quote(q, ""), s(&case["none"]), "quote safe='' {q:?}");
        assert_eq!(quote_plus(q, ""), s(&case["plus"]), "quote_plus {q:?}");
        assert_eq!(
            quote_plus(q, "/"),
            s(&case["plus_slash"]),
            "quote_plus / {q:?}"
        );
    }
}

#[test]
fn query_strings_match_cpython() {
    let pairs = |v: &Value| -> Vec<(String, String)> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|p| (s(&p[0]).to_string(), s(&p[1]).to_string()))
            .collect()
    };
    for case in vectors()["qs"].as_array().unwrap() {
        let q = s(&case["qs"]);
        assert_eq!(parse_qsl(q, true), pairs(&case["blank"]), "{q:?}");
        assert_eq!(parse_qsl(q, false), pairs(&case["noblank"]), "{q:?}");
    }
    for case in vectors()["urlencode"].as_array().unwrap() {
        assert_eq!(urlencode(&pairs(&case["pairs"])), s(&case["out"]));
    }
}

#[test]
fn normpath_matches_cpython() {
    for case in vectors()["normpath"].as_array().unwrap() {
        let p = s(&case["path"]);
        assert_eq!(normpath(p), s(&case["out"]), "normpath {p:?}");
    }
}

#[test]
fn parse_qs_groups_repeats_in_first_seen_order() {
    assert_eq!(
        parse_qs("b=1&a=2&b=3", true),
        vec![
            ("b".to_string(), vec!["1".to_string(), "3".to_string()]),
            ("a".to_string(), vec!["2".to_string()])
        ]
    );
}
