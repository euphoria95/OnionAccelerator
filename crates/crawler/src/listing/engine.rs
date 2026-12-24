//! The seam: one call that turns a fetched page into entries and next requests.
//! crawler/listing/engine.py.
//!
//! Profile selection is per host and happens once: the first page a host answers that a
//! *named* profile matches decides the template for the rest of that host's crawl.

use super::model::{dedupe, split_entries, Listing, PageRequest};
use super::navigate::{next_page, resolve, Location};
use super::page::Page;
use super::profile::Profile;
use super::registry::{find, load_profiles, FALLBACK};
use super::strategies::{self, anchors, ExtractContext, ExtractResult, Strategy};
use log::info;
use pycompat::{parse_qsl, py_repr, urlsplit};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// How much of a body a [match].body_regex is tested against (in characters).
pub const MATCH_BODY_LIMIT: usize = 512 * 1024;
/// Below this a match is not considered evidence of anything, and the fallback wins.
pub const MATCH_FLOOR: f64 = 0.0;

/// The first `n` characters of `s`, as `s[:n]` slices a Python str.
pub fn head_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Chooses a profile per host and reads pages with it.
pub struct ListingEngine {
    pub profiles: Vec<Profile>,
    pub allow_offsite: bool,
    forced: Option<usize>,
    fallback: usize,
    locked: Mutex<HashMap<String, usize>>,
    announced: Mutex<HashSet<String>>,
}

impl ListingEngine {
    pub fn new(
        profiles: Vec<Profile>,
        forced: Option<&str>,
        allow_offsite: bool,
    ) -> Result<ListingEngine, String> {
        let forced = match forced.filter(|f| !f.is_empty()) {
            None => None,
            Some(name) => match profiles.iter().position(|p| p.name == name) {
                Some(i) => Some(i),
                None => {
                    return Err(format!(
                        "unknown crawl profile {}; have: {}",
                        py_repr(name),
                        profiles
                            .iter()
                            .map(|p| p.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                }
            },
        };
        let fallback = profiles
            .iter()
            .position(|p| p.name == FALLBACK)
            .ok_or_else(|| format!("the {} profile is required", py_repr(FALLBACK)))?;
        Ok(ListingEngine {
            profiles,
            allow_offsite,
            forced,
            fallback,
            locked: Mutex::new(HashMap::new()),
            announced: Mutex::new(HashSet::new()),
        })
    }

    pub fn build(
        forced: Option<&str>,
        templates: &[String],
        allow_offsite: bool,
    ) -> Result<ListingEngine, String> {
        let profiles = load_profiles(templates).map_err(|e| e.0)?;
        ListingEngine::new(profiles, forced, allow_offsite)
    }

    pub fn forced(&self) -> Option<&Profile> {
        self.forced.map(|i| &self.profiles[i])
    }

    pub fn fallback(&self) -> &Profile {
        &self.profiles[self.fallback]
    }

    pub fn find(&self, name: &str) -> Option<&Profile> {
        find(&self.profiles, name)
    }

    // ------------------------------------------------------------ selection

    /// How well this profile matches, or None if one of its rules said no.
    pub fn score(&self, profile: &Profile, page: &Page) -> Option<f64> {
        let m = &profile.r#match;
        if !m.content_type.is_empty() {
            let ct = page.content_type.to_lowercase();
            if !m.content_type.iter().any(|c| ct.starts_with(c.as_str())) {
                return None;
            }
        }
        if !m.status.is_empty() && !m.status.contains(&(page.status as i64)) {
            return None;
        }
        if let Some(re) = &m.url_regex {
            if !re.search(&page.url) {
                return None;
            }
        }
        if let Some(re) = &m.body_regex {
            if !re.search(head_chars(&page.body, MATCH_BODY_LIMIT)) {
                return None;
            }
        }
        for (name, pattern) in &m.headers {
            if !pattern.search(page.header(name)) {
                return None;
            }
        }
        if m.title_regex.is_some() || m.generator_regex.is_some() {
            let root = page.soup().tree.root();
            if let Some(re) = &m.title_regex {
                if !re.search(&anchors::title(root).unwrap_or_default()) {
                    return None;
                }
            }
            if let Some(re) = &m.generator_regex {
                if !re.search(&anchors::generator(root).unwrap_or_default()) {
                    return None;
                }
            }
        }
        Some(f64::min(1.0, 0.25 * m.rule_count() as f64))
    }

    /// Every profile that matches, best first. What `--detect` prints.
    pub fn rank(&self, page: &Page) -> Vec<(f64, &Profile)> {
        let mut scored: Vec<(f64, &Profile)> = self
            .profiles
            .iter()
            .filter_map(|p| self.score(p, page).map(|s| (s, p)))
            .collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.priority.cmp(&a.1.priority))
                .then_with(|| a.1.name.cmp(&b.1.name))
        });
        scored
    }

    /// The profile this host is crawled with, deciding it on the first page a *named*
    /// profile matches. The fallback is never locked: it means "not identified yet".
    pub fn profile_for(&self, page: &Page) -> &Profile {
        if let Some(f) = self.forced() {
            return f;
        }
        let host = page.host();
        if let Some(&i) = self.locked.lock().unwrap().get(&host) {
            return &self.profiles[i];
        }
        let ranked = self.rank(page);
        let mut chosen = self.fallback();
        let mut chosen_score = 0.0;
        for (score, profile) in &ranked {
            if profile.name == FALLBACK || *score <= MATCH_FLOOR {
                continue;
            }
            chosen = profile;
            chosen_score = *score;
            break;
        }
        if chosen.name == FALLBACK {
            if self.announced.lock().unwrap().insert(host.clone()) {
                info!("[{host}] no template matched; reading structurally ({FALLBACK})");
            }
        } else {
            let index = self
                .profiles
                .iter()
                .position(|p| p.name == chosen.name)
                .unwrap();
            self.locked.lock().unwrap().insert(host.clone(), index);
            let unverified = if chosen.verified() {
                ""
            } else {
                " [unverified template]"
            };
            let label = if chosen.title.is_empty() {
                &chosen.name
            } else {
                &chosen.title
            };
            info!(
                "[{host}] profile: {} (match {chosen_score:.2}){unverified} -- {label}",
                chosen.name
            );
        }
        chosen
    }

    // ------------------------------------------------------------ reading

    /// One page as a listing: entries addressed, pagination queued. An `Err` is the
    /// exception the reference would raise, worded as `TypeName: message`.
    pub fn parse(&self, page: &Page, profile: Option<&Profile>) -> Result<Listing, String> {
        let profile = match profile {
            Some(p) => p,
            None => self.profile_for(page),
        };
        let strategy = strategies::get(&profile.extract.strategy).ok_or_else(|| {
            format!(
                "ValueError: profile {}: unknown strategy {}",
                profile.name,
                py_repr(&profile.extract.strategy)
            )
        })?;
        let result = self.read(strategy, page, profile)?;
        let request = page
            .request
            .clone()
            .unwrap_or_else(|| PageRequest::get(&page.url));
        let base = result.base_url.clone().unwrap_or_else(|| page.url.clone());
        let location = Location::of(profile, &base, &request);
        let mut entries = Vec::new();
        for raw in &result.entries {
            if let Some(entry) = resolve(&location, raw)? {
                entries.push(entry);
            }
        }
        let (directories, files) = split_entries(dedupe(entries));
        let mut more = Vec::new();
        if result.expandable {
            if let Some(following) = next_page(&location, &result, page_index(&location, &request))?
            {
                more.push(following);
            }
        }
        Ok(Listing {
            base_url: base,
            directories,
            files,
            is_index: self.is_index(profile, &result),
            confidence: result.confidence,
            title: result.title,
            generator: result.generator,
            profile: Some(profile.name.clone()),
            more,
            expandable: result.expandable,
        })
    }

    fn read(
        &self,
        strategy: &Strategy,
        page: &Page,
        profile: &Profile,
    ) -> Result<ExtractResult, String> {
        let ctx = ExtractContext {
            allow_offsite: self.allow_offsite,
            address_kind: profile.navigate.kind.clone(),
            trusted: self.trusts(profile, page),
        };
        (strategy.read)(page, &profile.extract.options, &ctx)
    }

    /// Does this template's own evidence cover *this* page? Re-checked per page, so an
    /// application at one path of an autoindexed host gets the structural guard back.
    fn trusts(&self, profile: &Profile, page: &Page) -> bool {
        profile.name != FALLBACK && self.score(profile, page).is_some()
    }

    /// May this page be expanded? The structural reader's guess for the fallback; a
    /// matched profile's strategy veto (an empty multistatus, a JSON error page) for the
    /// rest.
    fn is_index(&self, profile: &Profile, result: &ExtractResult) -> bool {
        if profile.name == FALLBACK {
            return result.is_index;
        }
        result.confidence > 0.0 && result.is_index
    }
}

/// Which page of this directory we are on, counting from zero.
fn page_index(location: &Location, request: &PageRequest) -> i64 {
    let paginate = &location.profile.paginate;
    if !paginate.enabled() {
        return 0;
    }
    let query = urlsplit(&request.url).map(|p| p.query).unwrap_or_default();
    let mut value: Option<String> = None;
    for (k, v) in parse_qsl(&query, true) {
        if k == paginate.param {
            value = Some(v);
        }
    }
    let Some(value) = value else { return 0 };
    let digits = value.trim_start_matches('-');
    if !pycompat::py_isdigit(digits) {
        return 0;
    }
    let n: i64 = value.parse().unwrap_or(0);
    (n - paginate.start).max(0)
}
