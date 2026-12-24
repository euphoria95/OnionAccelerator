//! `--detect`: ask what a target is before spending a crawl finding out.
//! crawler/listing/detect.py.
//!
//! The passive half ranks every profile against the seed page, exactly as the crawler
//! does. The active half sends each candidate's `[probe]` request: the only way to
//! identify a single-page app, and something the user opts into.

use super::engine::{head_chars, ListingEngine};
use super::model::{headers_tuple, PageRequest};
use super::page::Page;
use super::profile::{Profile, NAV_HREF};
use super::registry::FALLBACK;
use log::debug;
use pycompat::urljoin;
use std::cmp::Ordering;

/// One profile's verdict on one target.
#[derive(Debug, Clone)]
pub struct Finding<'e> {
    pub profile: &'e Profile,
    pub score: f64,
    pub entries: usize,
    pub directories: usize,
    pub files: usize,
    pub sample: Option<String>,
    pub probed: bool,
    pub error: Option<String>,
    pub is_index: bool,
}

impl<'e> Finding<'e> {
    fn new(profile: &'e Profile, score: f64) -> Finding<'e> {
        Finding {
            profile,
            score,
            entries: 0,
            directories: 0,
            files: 0,
            sample: None,
            probed: false,
            error: None,
            is_index: false,
        }
    }

    /// Did reading the page this way produce a listing the crawler would expand?
    pub fn usable(&self) -> bool {
        self.error.is_none() && self.entries > 0 && self.is_index
    }
}

/// A fetch: `Ok(None)` is "nothing came back", `Err` an exception the reference raised.
pub type Fetch<'f> = dyn Fn(&PageRequest) -> Result<Option<Page>, String> + 'f;

/// Every profile that matches the fetched page, best first, each one tried.
pub fn rank<'e>(engine: &'e ListingEngine, page: &Page) -> Vec<Finding<'e>> {
    let mut findings: Vec<Finding> = engine
        .rank(page)
        .into_iter()
        .map(|(score, profile)| try_profile(engine, page, profile, score))
        .collect();
    findings.sort_by(order);
    findings
}

/// Fetch the seed, rank the profiles, then probe the ones that ask for it.
pub fn detect<'e>(
    engine: &'e ListingEngine,
    seed: &str,
    fetch: &Fetch,
    probe: bool,
) -> Result<Vec<Finding<'e>>, String> {
    let Some(page) = fetch(&PageRequest::get(seed))? else {
        return Ok(Vec::new());
    };
    let mut findings = rank(engine, &page);
    if !probe {
        return Ok(findings);
    }
    // Round one asks only the profiles whose [match] fired but which read nothing: the
    // signature of a single-page app. Round two, everything else that offers a probe,
    // runs only if round one found nothing at all.
    let matched: Vec<String> = findings.iter().map(|f| f.profile.name.clone()).collect();
    let round_one: Vec<&Profile> = engine
        .profiles
        .iter()
        .filter(|p| p.probe.is_some() && matched.contains(&p.name))
        .collect();
    let round_two: Vec<&Profile> = engine
        .profiles
        .iter()
        .filter(|p| p.probe.is_some() && !matched.contains(&p.name))
        .collect();
    for candidates in [round_one, round_two] {
        if findings.iter().any(Finding::usable) {
            break;
        }
        for profile in candidates {
            let Some(finding) = probe_one(engine, profile, seed, fetch) else {
                continue;
            };
            // The probe read the real listing; it supersedes whatever the shell said.
            findings.retain(|f| f.profile.name != profile.name);
            let usable = finding.usable();
            findings.push(finding);
            if usable {
                break;
            }
        }
    }
    findings.sort_by(order);
    Ok(findings)
}

fn probe_one<'e>(
    engine: &'e ListingEngine,
    profile: &'e Profile,
    seed: &str,
    fetch: &Fetch,
) -> Option<Finding<'e>> {
    let spec = profile.probe.as_ref()?;
    let url = if spec.path.is_empty() {
        seed.to_string()
    } else {
        urljoin(seed, &spec.path).unwrap_or_else(|_| seed.to_string())
    };
    let body = spec
        .body
        .as_deref()
        .unwrap_or("")
        .replace("{path}", "")
        .replace("{seed}", seed);
    let request = PageRequest {
        url,
        method: spec.method.clone(),
        headers: headers_tuple(&spec.headers),
        body: Some(body).filter(|b| !b.is_empty()),
        path: Some(String::new()),
        profile: Some(profile.name.clone()),
        endpoint: false,
    };
    let page = match fetch(&request) {
        Ok(Some(p)) => p,
        Ok(None) => return None,
        Err(e) => {
            debug!("probe {} failed: {e}", profile.name);
            let mut f = Finding::new(profile, 0.0);
            f.probed = true;
            f.error = Some(e);
            return Some(f);
        }
    };
    if let Some(re) = &spec.expect_regex {
        if !re.search(head_chars(&page.body, 65536)) {
            return None;
        }
    }
    let mut finding = try_profile(engine, &page, profile, 0.5);
    finding.probed = true;
    Some(finding)
}

fn try_profile<'e>(
    engine: &ListingEngine,
    page: &Page,
    profile: &'e Profile,
    score: f64,
) -> Finding<'e> {
    let mut f = Finding::new(profile, score);
    match engine.parse(page, Some(profile)) {
        Err(e) => f.error = Some(e),
        Ok(listing) => {
            f.sample = listing
                .directories
                .first()
                .map(|d| d.url.clone())
                .or_else(|| listing.files.first().map(|e| e.fetch_url().to_string()));
            f.entries = listing.total();
            f.directories = listing.directories.len();
            f.files = listing.files.len();
            f.is_index = listing.is_index;
        }
    }
    f
}

/// Does this template read a page the way the crawler would with no template at all?
fn reads_like_the_fallback(profile: &Profile) -> bool {
    profile.extract.strategy == "anchors"
        && profile.navigate.kind == NAV_HREF
        && !profile.paginate.enabled()
        && !profile.download.enabled()
}

/// Best first: something that worked, then the strongest match, then priority.
fn order(a: &Finding, b: &Finding) -> Ordering {
    (!a.usable())
        .cmp(&!b.usable())
        .then_with(|| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal))
        .then_with(|| b.profile.priority.cmp(&a.profile.priority))
        .then_with(|| a.profile.name.cmp(&b.profile.name))
}

fn ljust(s: &str, width: usize) -> String {
    format!("{s}{}", " ".repeat(width.saturating_sub(s.chars().count())))
}

/// The report `--detect` prints, ending in the command to run next.
pub fn render(findings: &[Finding], seed: &str, extra_flags: &str) -> String {
    if findings.is_empty() {
        return format!("{seed}\n  the seed could not be fetched; nothing was read.\n");
    }
    let width = findings
        .iter()
        .map(|f| f.profile.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = vec![seed.to_string(), String::new()];
    lines.push(format!(
        "  {}  MATCH  ENTRIES  DIRS  FILES  NOTE",
        ljust("PROFILE", width)
    ));
    for f in findings {
        let mut note = f.error.clone().unwrap_or_else(|| {
            if f.probed {
                "probed".into()
            } else {
                String::new()
            }
        });
        if note.is_empty() && f.entries > 0 && !f.is_index {
            note = format!("refused: not a listing ({} link(s) read anyway)", f.entries);
        }
        if note.is_empty() && !f.profile.verified() {
            note = "unverified template".into();
        }
        lines.push(format!(
            "  {}  {:>5.2}  {:>7}  {:>4}  {:>5}  {note}",
            ljust(&f.profile.name, width),
            f.score,
            f.entries,
            f.directories,
            f.files
        ));
        if let Some(sample) = &f.sample {
            lines.push(format!("  {}         e.g. {sample}", " ".repeat(width)));
        }
    }
    let best = &findings[0];
    lines.push(String::new());
    if !best.usable() {
        lines.push(
            "  No profile read this page as a listing. If the target is a single-page app, \
             its API is what to point --templates at."
                .into(),
        );
    } else if reads_like_the_fallback(best.profile) {
        if best.profile.name != FALLBACK {
            lines.push(format!(
                "  Recognised as {}, which reads the page the same way the default does.",
                best.profile.name
            ));
        }
        lines.push("  The structural reader handles this target; no --profile needed:".into());
        lines.push(format!(
            "    onion-accelerator --mode crawl --url {seed}{extra_flags}"
        ));
    } else {
        let verify = if best.profile.verified() {
            ""
        } else {
            "\n  (that template is unverified -- check the first few pages of the run)"
        };
        lines.push("  Crawl it with:".into());
        lines.push(format!(
            "    onion-accelerator --mode crawl --url {seed} --profile {}{extra_flags}{verify}",
            best.profile.name
        ));
    }
    lines.join("\n") + "\n"
}
