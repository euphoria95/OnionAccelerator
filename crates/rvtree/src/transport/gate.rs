//! Proof-of-work interstitials that stand between a URL and the bytes behind it.
//!
//! Some onion services front their downloads with a JavaScript challenge: the first GET
//! returns an HTML page, not the file, and the real entity only appears after the client
//! hashes its way to a nonce and posts it back. Everything that is not a browser sees a
//! 200 carrying `text/html` and reports something misleading about Content-Length or
//! ranges, when the truth is that it never reached the file at all.
//!
//! The challenge is a cost function, not a secret: the page hands out the input, the
//! difficulty and the endpoint to post to, and any client willing to spend the CPU may
//! pass. So this module spends it. Two properties of these gates shape everything
//! downstream: the URL a gate grants is **single-use**, and it is usually served by the
//! application rather than the web server, so it comes with `Accept-Ranges: none`.

use super::http::{join_url, Circuit, Headers, RequestError, Response};
use crate::error::{Error, Result};
use log::{debug, info};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

static FORM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<form[^>]*\baction\s*=\s*["']([^"']+)["'][^>]*>(.*?)</form>"#).unwrap()
});
static INPUT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<input[^>]*\bname\s*=\s*["']([^"']+)["'][^>]*>"#).unwrap());
static VALUE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bvalue\s*=\s*["']([^"']*)["']"#).unwrap());
static DIFFICULTY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bdifficulty\s*=\s*(\d+)").unwrap());
static SHA256_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)["']SHA-?256["']"#).unwrap());

/// A gate worth solving states its difficulty as a count of leading hex zeros. Each step
/// costs sixteen times the last, so 7 is already minutes; the ceiling stops a page that
/// means something else entirely from burning a core.
pub const MAX_DIFFICULTY: u32 = 7;

/// A challenge page is a few KiB. Anything larger is the payload itself and must never
/// be pulled into memory to be pattern-matched.
pub const MAX_BODY: usize = 256 * 1024;

/// How many gates one request may pass through. A gate redirecting to another gate is a
/// loop, not a protocol.
pub const MAX_GATES: usize = 2;

/// A parsed proof-of-work page: hash `seed + nonce` until the digest starts with zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub seed: String,
    pub difficulty: u32,
    pub action: String,
    pub seed_field: String,
    pub nonce_field: String,
}

/// True when the response is plainly the entity, so the body need not be read.
pub fn looks_like_payload(headers: &Headers) -> bool {
    let ctype = headers
        .get("content-type")
        .map(|v| v.to_lowercase())
        .unwrap_or_default();
    !ctype.contains("html")
}

/// Parse a proof-of-work challenge out of an HTML body, or return `None`.
///
/// Deliberately narrow: it wants a form, a seed in it, a stated difficulty and a SHA-256
/// in the script. A page missing any of those is some other kind of HTML — a login form,
/// an error page — and this must not claim it can pass those.
pub fn detect(body: &str, url: &str) -> Result<Option<Challenge>> {
    if body.is_empty() || !body.to_lowercase().contains("<form") {
        return Ok(None);
    }
    let Some(difficulty) = DIFFICULTY_RE.captures(body) else {
        return Ok(None);
    };
    if !SHA256_RE.is_match(body) {
        return Ok(None);
    }
    for form in FORM_RE.captures_iter(body) {
        let action = &form[1];
        let inner = &form[2];
        // Insertion-ordered, with a repeated name keeping its first position and its
        // last value, as a Python dict built field by field does.
        let mut fields: Vec<(String, String)> = Vec::new();
        for input in INPUT_RE.captures_iter(inner) {
            let tag = input.get(0).unwrap().as_str();
            let value = VALUE_RE
                .captures(tag)
                .map(|m| m[1].to_string())
                .unwrap_or_default();
            let name = input[1].to_string();
            match fields.iter_mut().find(|(k, _)| *k == name) {
                Some(slot) => slot.1 = value,
                None => fields.push((name, value)),
            }
        }
        let pick = |names: &[&str]| {
            fields
                .iter()
                .find(|(k, _)| names.contains(&k.to_lowercase().as_str()))
                .cloned()
        };
        let seed = pick(&["challenge", "seed", "token"]);
        let nonce = pick(&["nonce", "answer", "solution"]);
        let (Some((seed_field, seed)), Some((nonce_field, _))) = (seed, nonce) else {
            continue;
        };
        if seed.is_empty() {
            continue;
        }
        let difficulty: u64 = difficulty[1].parse().unwrap_or(u64::MAX);
        if !(1..=MAX_DIFFICULTY as u64).contains(&difficulty) {
            return Err(Error::transport(format!(
                "proof-of-work difficulty {difficulty} is outside what rvtree will spend \
                 (1-{MAX_DIFFICULTY}); each step costs sixteen times the one before"
            )));
        }
        let action = join_url(url, action).map_err(Error::transport)?;
        return Ok(Some(Challenge {
            seed,
            difficulty: difficulty as u32,
            action,
            seed_field,
            nonce_field,
        }));
    }
    Ok(None)
}

/// Find a nonce whose `sha256(seed + nonce)` starts with the required zeros.
///
/// Straight-line and single-threaded: at the difficulties these gates use it finishes in
/// well under a second, which is nothing beside one Tor round trip.
pub fn solve(challenge: &Challenge) -> String {
    let started = Instant::now();
    let zeros = challenge.difficulty as usize;
    let mut nonce: u64 = 0;
    let mut prefix = Sha256::new();
    prefix.update(challenge.seed.as_bytes());
    loop {
        let mut h = prefix.clone();
        h.update(nonce.to_string().as_bytes());
        let digest = h.finalize();
        let ok = (0..zeros).all(|i| {
            let byte = digest[i / 2];
            let nibble = if i % 2 == 0 { byte >> 4 } else { byte & 0x0f };
            nibble == 0
        });
        if ok {
            debug!(
                "solved difficulty {} in {nonce} hashes ({:.2}s)",
                challenge.difficulty,
                started.elapsed().as_secs_f64()
            );
            return nonce.to_string();
        }
        nonce += 1;
    }
}

/// Solve the challenge in `response` and return the URL it grants, if any.
///
/// `None` means the response was not a gate and the caller should use it as is. The
/// returned URL is single-use: it is the answer to *this* request.
fn pass_gate(circuit: &Circuit, response: &mut Response, url: &str) -> Result<Option<String>> {
    if response.status != 200 || looks_like_payload(&response.headers) {
        return Ok(None);
    }
    let body = match response.peek(MAX_BODY) {
        Ok(b) => String::from_utf8_lossy(b).into_owned(),
        Err(e) => return Err(Error::transport(format!("could not reach {url}: {e}"))),
    };
    let Some(challenge) = detect(&body, url)? else {
        return Ok(None);
    };
    info!(
        "{url} is behind a proof-of-work gate (difficulty {}); solving it",
        challenge.difficulty
    );
    let nonce = solve(&challenge);
    let posted = circuit
        .post_form(
            &challenge.action,
            &[
                (challenge.seed_field.as_str(), challenge.seed.as_str()),
                (challenge.nonce_field.as_str(), nonce.as_str()),
            ],
        )
        .map_err(|e| {
            Error::transport(format!(
                "could not reach {}: {}",
                challenge.action,
                e.message()
            ))
        })?;
    let location = posted.header("location").map(str::to_string);
    let location = match location {
        Some(l) if matches!(posted.status, 301 | 302 | 303 | 307 | 308) => l,
        _ => {
            return Err(Error::transport(format!(
                "proof-of-work answer was rejected by {} (HTTP {}); the challenge may have expired",
                challenge.action, posted.status
            )))
        }
    };
    let granted = join_url(&challenge.action, &location).map_err(Error::transport)?;
    info!("gate passed; the entity is at {granted}");
    Ok(Some(granted))
}

/// What a gated GET can fail with: the request itself, or the gate.
pub enum GetError {
    Request(RequestError),
    Gate(Error),
}

/// GET `url`, passing any proof-of-work gate in the way.
///
/// Returns the response for the *entity*, with its body untouched, and the URL it
/// finally came from — which is not the URL asked for when a gate redirected.
pub fn get(
    circuit: &Circuit,
    url: &str,
    headers: &[(&str, &str)],
    deadline: Option<Duration>,
) -> std::result::Result<(Response, String), GetError> {
    let mut current = url.to_string();
    for _ in 0..=MAX_GATES {
        let mut response = circuit
            .get(&current, headers, deadline)
            .map_err(GetError::Request)?;
        match pass_gate(circuit, &mut response, &current).map_err(GetError::Gate)? {
            None => return Ok((response, current)),
            Some(granted) => current = granted,
        }
    }
    Err(GetError::Gate(Error::transport(format!(
        "{url} is behind more than {MAX_GATES} chained gates; giving up"
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><body>
  <form id="form" method="POST" action="/verify" style="display:none;">
    <input type="hidden" name="challenge" value="abc123">
    <input type="hidden" name="nonce" id="nonce">
  </form>
  <script>const difficulty =  3 ; crypto.subtle.digest("SHA-256", x)</script>
</body></html>"#;

    #[test]
    fn detects_and_solves() {
        let c = detect(PAGE, "http://h/files/a.7z").unwrap().unwrap();
        assert_eq!(c.seed, "abc123");
        assert_eq!(c.difficulty, 3);
        assert_eq!(c.action, "http://h/verify");
        assert_eq!(c.seed_field, "challenge");
        assert_eq!(c.nonce_field, "nonce");
        let nonce = solve(&c);
        let digest = Sha256::digest(format!("abc123{nonce}").as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert!(hex.starts_with("000"));
    }

    #[test]
    fn ignores_other_html() {
        assert!(
            detect("<html>login <form action='/x'></form></html>", "http://h/")
                .unwrap()
                .is_none()
        );
        let no_sha = PAGE.replace("SHA-256", "MD5");
        assert!(detect(&no_sha, "http://h/").unwrap().is_none());
    }

    #[test]
    fn refuses_absurd_difficulty() {
        let hard = PAGE.replace("difficulty =  3", "difficulty = 12");
        assert!(detect(&hard, "http://h/").is_err());
    }
}
