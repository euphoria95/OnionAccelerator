//! How a listed row becomes the next request: crawler/listing/navigate.py.
//!
//! ```text
//! href      the link is the address           /dumps/raw/
//! query     the path is a query parameter     /index.php?p=dumps/raw
//! encoded   the path is one escaped segment   /r/fm/TOK/dumps%2Fraw
//! api       the path is a field in a request  POST /api/fs/list {"path": "/dumps/raw"}
//! ```
//!
//! Template placeholders are substituted by name rather than by a format engine, because
//! an API body is JSON and JSON is made of braces.

use super::model::{Entry, PageRequest};
use super::profile::{Profile, NAV_API, NAV_ENCODED, NAV_HREF, NAV_QUERY, PAGE_CURSOR, PAGE_QUERY};
use super::strategies::anchors::has_extension;
use super::strategies::{ExtractResult, RawEntry};
use crate::urlnorm::{dir_url, match_segments, norm, normalize_url};
use pycompat::{parse_qsl, quote, unquote, urlencode, urljoin, urlsplit, urlunsplit};

/// An ordered dict of query parameters: first insertion keeps its place, last value wins.
#[derive(Default)]
struct Params(Vec<(String, String)>);

impl Params {
    fn from_query(query: &str) -> Params {
        let mut p = Params::default();
        for (k, v) in parse_qsl(query, true) {
            p.set(&k, &v);
        }
        p
    }

    fn set(&mut self, k: &str, v: &str) {
        match self.0.iter_mut().find(|(key, _)| key == k) {
            Some(slot) => slot.1 = v.to_string(),
            None => self.0.push((k.to_string(), v.to_string())),
        }
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
    }

    fn update(&mut self, other: &Params) {
        for (k, v) in &other.0 {
            self.set(k, v);
        }
    }
}

/// `str.strip(chars)`: strip any of these characters from both ends.
fn strip_chars<'a>(s: &'a str, chars: &str) -> &'a str {
    s.trim_matches(|c| chars.contains(c))
}

/// Where a page sits, in the terms its own addressing scheme uses.
#[derive(Debug, Clone)]
pub struct Location<'p> {
    pub profile: &'p Profile,
    pub page_url: String,
    pub request: PageRequest,
    pub root: String,
    /// The logical directory the page lists: what goes in `?p=` or in the API body.
    pub path: String,
}

impl<'p> Location<'p> {
    pub fn of(profile: &'p Profile, page_url: &str, request: &PageRequest) -> Location<'p> {
        let page_url = norm(page_url);
        let nav = &profile.navigate;
        let parts = urlsplit(&page_url).unwrap_or_default();
        let (path, root) = match nav.kind.as_str() {
            NAV_QUERY => {
                let query = Params::from_query(&parts.query);
                let path = match &request.path {
                    Some(p) => p.clone(),
                    None => query.get(&nav.param).unwrap_or("").to_string(),
                };
                (
                    path,
                    urlunsplit(&parts.scheme, &parts.netloc, &parts.path, "", ""),
                )
            }
            NAV_ENCODED => {
                let prefix = nav.prefix.trim_matches('/');
                let segments = match_segments(&page_url);
                let keep: Vec<&str> = if prefix.is_empty() {
                    Vec::new()
                } else {
                    prefix.split('/').collect()
                };
                let path = if segments.len() > keep.len() {
                    segments[keep.len()..].join("/")
                } else {
                    String::new()
                };
                let root = urlunsplit(
                    &parts.scheme,
                    &parts.netloc,
                    &format!("/{}", keep.join("/")),
                    "",
                    "",
                );
                (path, root)
            }
            NAV_API => {
                // The request is the only thing that knows where an API answer came from.
                let path = request.path.clone().unwrap_or_default();
                (path, urlunsplit(&parts.scheme, &parts.netloc, "", "", ""))
            }
            _ => (
                String::new(),
                dir_url(&page_url).unwrap_or_else(|_| page_url.clone()),
            ),
        };
        Location {
            profile,
            page_url,
            request: request.clone(),
            root,
            path: path.trim_matches('/').to_string(),
        }
    }

    pub fn origin(&self) -> String {
        let parts = urlsplit(&self.page_url).unwrap_or_default();
        urlunsplit(&parts.scheme, &parts.netloc, "", "", "")
    }
}

fn verr(e: pycompat::UrlError) -> String {
    format!("ValueError: {e}")
}

/// One raw row as an addressable entry, or None if it addresses nothing new.
pub fn resolve(location: &Location, raw: &RawEntry) -> Result<Option<Entry>, String> {
    let nav = &location.profile.navigate;
    let child_path = child_path(location, raw)?;
    if nav.kind != NAV_HREF {
        if let Some(cp) = &child_path {
            if is_self_or_above(&location.path, cp) {
                return Ok(None);
            }
        }
    }
    let is_dir = raw.is_dir.unwrap_or_else(|| infer_dir(raw));
    let url = entry_url(location, raw, child_path.as_deref(), is_dir)?;
    if url.is_empty() {
        return Ok(None);
    }
    let request = if is_dir {
        Some(entry_request(location, child_path.as_deref(), &url)?)
    } else {
        None
    };
    let download = if is_dir {
        None
    } else {
        download_url(location, raw, child_path.as_deref(), &url)?
    };
    Ok(Some(Entry {
        url,
        name: raw.name.clone(),
        is_dir,
        size_bytes: if is_dir { None } else { raw.size_bytes },
        mtime_text: raw.mtime_text.clone(),
        request,
        download_url: download,
    }))
}

/// The first request for a seed URL, in the profile's own scheme.
pub fn seed_request(profile: &Profile, url: &str) -> Result<PageRequest, String> {
    let normalized = normalize_url(url).map_err(verr)?;
    if profile.navigate.kind != NAV_API {
        let location = Location::of(profile, url, &PageRequest::get(url));
        return Ok(PageRequest {
            path: Some(location.path).filter(|p| !p.is_empty()),
            ..PageRequest::get_with_profile(&normalized, Some(&profile.name))
        });
    }
    let path = strip_prefix(
        &urlsplit(&normalized).map_err(verr)?.path,
        &profile.navigate.prefix,
    );
    let seeded = PageRequest {
        path: Some(path.clone()),
        ..PageRequest::get_with_profile(&normalized, Some(&profile.name))
    };
    let location = Location::of(profile, url, &seeded);
    api_request(&location, &placeholders(&location, &path, "", "", ""))
}

/// The request for the rest of this same directory, if there is one.
pub fn next_page(
    location: &Location,
    result: &ExtractResult,
    page_index: i64,
) -> Result<Option<PageRequest>, String> {
    let paginate = &location.profile.paginate;
    if !paginate.enabled() || page_index >= paginate.max_pages {
        return Ok(None);
    }
    if paginate.kind == PAGE_QUERY {
        // Without an explicit "there is more" flag, the only sound stop is an empty page.
        if result.entries.is_empty() {
            return Ok(None);
        }
        let mut extra = Params::default();
        extra.set(
            &paginate.param,
            &(page_index + paginate.start + 1).to_string(),
        );
        return requeried(location, &extra, &location.path).map(Some);
    }
    if paginate.kind == PAGE_CURSOR {
        let Some(cursor) = result.cursor.as_deref().filter(|c| !c.is_empty()) else {
            return Ok(None);
        };
        let values = placeholders(location, &location.path, "", "", cursor);
        if location.profile.navigate.kind == NAV_API {
            return api_request(location, &values).map(Some);
        }
        let mut extra = Params::default();
        extra.set(&paginate.param, cursor);
        return requeried(location, &extra, &location.path).map(Some);
    }
    Ok(None)
}

// ---------------------------------------------------------------- addressing

/// The child's path in the scheme's terms, or None when the link is the address.
fn child_path(location: &Location, raw: &RawEntry) -> Result<Option<String>, String> {
    let nav = &location.profile.navigate;
    if let Some(p) = &raw.path {
        return Ok(Some(p.trim_matches('/').to_string()));
    }
    let href = raw.href.as_deref().filter(|h| !h.is_empty());
    if nav.kind == NAV_HREF {
        return Ok(if href.is_some() {
            None
        } else {
            Some(raw.name.clone())
        });
    }
    if let (Some(h), true) = (href, nav.kind == NAV_API) {
        // WebDAV's shape: each answer states a real href, and that href is the path.
        let joined = urljoin(&location.page_url, h).map_err(verr)?;
        let path = urlsplit(&joined).map_err(verr)?.path;
        return Ok(Some(strip_prefix(&path, &nav.prefix)));
    }
    let parent = &location.path;
    Ok(Some(if parent.is_empty() {
        raw.name.clone()
    } else {
        strip_chars(&format!("{parent}{}{}", nav.join, raw.name), &nav.join).to_string()
    }))
}

/// The entry's own address: what gets recorded, and what a file is fetched from.
fn entry_url(
    location: &Location,
    raw: &RawEntry,
    child_path: Option<&str>,
    is_dir: bool,
) -> Result<String, String> {
    let slash = if is_dir { "/" } else { "" };
    let nav = &location.profile.navigate;
    let root = location.root.trim_end_matches('/');
    match nav.kind.as_str() {
        NAV_HREF => {
            if let Some(h) = raw.href.as_deref().filter(|h| !h.is_empty()) {
                return normalize_url(h).map_err(verr);
            }
            match child_path.filter(|c| !c.is_empty()) {
                Some(c) => normalize_url(&format!("{root}/{}{slash}", quote_path(c))).map_err(verr),
                None => Ok(String::new()),
            }
        }
        NAV_ENCODED => match child_path.filter(|c| !c.is_empty()) {
            Some(c) => normalize_url(&format!("{root}/{}", quote(c, ""))).map_err(verr),
            None => Ok(String::new()),
        },
        NAV_QUERY => match child_path {
            Some(c) => {
                let mut params = Params::default();
                params.set(&nav.param, c);
                with_query(&location.root, &location.page_url, &params)
            }
            None => Ok(String::new()),
        },
        // api: the browse URL is not something a user can open, so the entry gets a
        // stable synthetic path: it is the manifest's identity for the file.
        _ => match child_path {
            Some(c) => normalize_url(&format!("{}/{}{slash}", location.origin(), quote_path(c)))
                .map_err(verr),
            None => Ok(String::new()),
        },
    }
}

/// How to list this child.
fn entry_request(
    location: &Location,
    child_path: Option<&str>,
    url: &str,
) -> Result<PageRequest, String> {
    let nav = &location.profile.navigate;
    let profile = Some(location.profile.name.as_str());
    if nav.kind != NAV_API {
        return Ok(PageRequest {
            path: child_path.map(String::from),
            ..PageRequest::get_with_profile(url, profile)
        });
    }
    api_request(
        location,
        &placeholders(location, child_path.unwrap_or(""), "", "", ""),
    )
}

fn api_request(location: &Location, values: &[(&str, String)]) -> Result<PageRequest, String> {
    let nav = &location.profile.navigate;
    let path_raw = values
        .iter()
        .find(|(k, _)| *k == "path_raw")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    Ok(PageRequest {
        url: normalize_url(&fill(&nav.url, values, Encode::Url)).map_err(verr)?,
        method: nav.method.clone(),
        headers: nav.headers.clone(),
        body: nav
            .body
            .as_deref()
            .filter(|b| !b.is_empty())
            .map(|b| fill(b, values, Encode::Json)),
        path: Some(path_raw),
        profile: Some(location.profile.name.clone()),
        // The URL is the template's endpoint, not the directory's address: the frontier
        // must not re-point this request at the job's own URL.
        endpoint: true,
    })
}

fn download_url(
    location: &Location,
    raw: &RawEntry,
    child_path: Option<&str>,
    url: &str,
) -> Result<Option<String>, String> {
    let download = &location.profile.download;
    if !download.enabled() {
        return Ok(None);
    }
    let path = child_path.filter(|c| !c.is_empty()).unwrap_or(&raw.name);
    let href = raw.href.as_deref().filter(|h| !h.is_empty()).unwrap_or(url);
    let values = placeholders(location, path, href, &raw.name, "");
    normalize_url(&fill(&download.url, &values, Encode::Url))
        .map(Some)
        .map_err(verr)
}

/// The page's own URL with some query parameters replaced.
fn requeried(location: &Location, extra: &Params, path: &str) -> Result<PageRequest, String> {
    let nav = &location.profile.navigate;
    let mut params = Params::default();
    if nav.kind == NAV_QUERY {
        params.set(&nav.param, path);
    }
    params.update(extra);
    Ok(PageRequest {
        path: Some(path.to_string()),
        ..PageRequest::get_with_profile(
            &with_query(&location.root, &location.page_url, &params)?,
            Some(&location.profile.name),
        )
    })
}

/// `root` with the page's other query parameters kept and `params` set on top: a
/// manager that needs `?token=...&p=dir` loses its session without the others.
fn with_query(root: &str, page_url: &str, params: &Params) -> Result<String, String> {
    let mut existing = Params::from_query(&urlsplit(page_url).map_err(verr)?.query);
    existing.update(params);
    let parts = urlsplit(root).map_err(verr)?;
    normalize_url(&urlunsplit(
        &parts.scheme,
        &parts.netloc,
        &parts.path,
        &urlencode(&existing.0),
        "",
    ))
    .map_err(verr)
}

// ---------------------------------------------------------------- helpers

fn placeholders(
    location: &Location,
    path: &str,
    href: &str,
    name: &str,
    cursor: &str,
) -> Vec<(&'static str, String)> {
    vec![
        ("origin", location.origin()),
        ("root", location.root.trim_end_matches('/').to_string()),
        ("base", location.page_url.clone()),
        ("path", path.to_string()),
        ("path_raw", path.to_string()),
        // The directory the row was listed in: `?p=DIR&dl=NAME` needs the parent.
        ("parent", location.path.clone()),
        ("name", name.to_string()),
        ("href", href.to_string()),
        ("cursor", cursor.to_string()),
    ]
}

#[derive(Clone, Copy, PartialEq)]
enum Encode {
    Url,
    Json,
}

/// Substitute `{name}` placeholders, escaping for where the result is going. Only the
/// names supplied are replaced; anything else is left exactly as written.
fn fill(template: &str, values: &[(&str, String)], encode: Encode) -> String {
    let mut out = template.to_string();
    for (key, value) in values {
        let token = format!("{{{key}}}");
        if !out.contains(&token) {
            continue;
        }
        let replacement = if *key == "path_raw" {
            value.clone()
        } else if encode == Encode::Json {
            let quoted = rvtree::pyjson::compact(&serde_json::Value::String(value.clone()));
            quoted[1..quoted.len() - 1].to_string()
        } else if ["origin", "root", "base", "href"].contains(key) {
            value.clone()
        } else {
            quote_path(value)
        };
        out = out.replace(&token, &replacement);
    }
    out
}

/// A URL path with the target's route prefix removed, decoded, as a logical path.
pub fn strip_prefix(path: &str, prefix: &str) -> String {
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let keep: Vec<&str> = prefix.split('/').filter(|s| !s.is_empty()).collect();
    if !keep.is_empty() && segments.len() >= keep.len() && segments[..keep.len()] == keep[..] {
        segments.drain(..keep.len());
    }
    unquote(&segments.join("/"))
}

/// Percent-encode a path for a URL, keeping the separators as separators.
fn quote_path(path: &str) -> String {
    quote(path, "/")
}

/// Decide a kind the page did not state: a trailing slash is authoritative, and past
/// that "no extension and no size" is a directory.
fn infer_dir(raw: &RawEntry) -> bool {
    if let Some(h) = raw.href.as_deref().filter(|h| !h.is_empty()) {
        if urlsplit(h).map(|p| p.path.ends_with('/')).unwrap_or(false) {
            return true;
        }
    }
    if raw.path.as_deref().is_some_and(|p| p.ends_with('/')) {
        return true;
    }
    if raw.size_bytes.is_some() {
        return false;
    }
    !has_extension(&raw.name)
}

/// Is this row the directory we are already in, or one of its ancestors?
fn is_self_or_above(current: &str, child: &str) -> bool {
    let cur: Vec<&str> = current.split('/').filter(|p| !p.is_empty()).collect();
    let ch: Vec<&str> = child.split('/').filter(|p| !p.is_empty()).collect();
    ch.len() <= cur.len() && cur[..ch.len()] == ch[..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_escape_for_their_destination() {
        let v = vec![
            ("path", "a b/é\"".to_string()),
            ("path_raw", "a b".to_string()),
        ];
        assert_eq!(fill("/x?p={path}", &v, Encode::Url), "/x?p=a%20b/%C3%A9%22");
        assert_eq!(
            fill("{\"path\": \"{path}\"}", &v, Encode::Json),
            "{\"path\": \"a b/\\u00e9\\\"\"}"
        );
        assert_eq!(fill("{path_raw}|{other}", &v, Encode::Url), "a b|{other}");
    }

    #[test]
    fn a_route_prefix_comes_off_a_path() {
        assert_eq!(strip_prefix("/api/fs/pub%20x/", "api/fs"), "pub x");
        assert_eq!(strip_prefix("/pub/", ""), "pub");
    }
}
