//! URL normalisation and scope tests: crawler/urlnorm.py.
//!
//! The frontier's deduplication and the parser's filtering have to agree exactly on what
//! "the same URL" means, so there is one implementation, used by both. A URL is read here
//! in three ways:
//!
//! * [`normalize_url`]: the canonical *spelling*, which stays fetchable;
//! * [`path_segments`]: the faithful reading, for what gets written down;
//! * [`match_segments`]: the tolerant reading, for every scope and identity question.

use pycompat::{normpath, unquote, unquote_plus, urlsplit, urlunsplit, UrlError};

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// Canonical form of `url` for comparison, deduplication and storage.
///
/// Drops the fragment, lowercases scheme and host, removes a redundant default port, and
/// collapses `.`/`..` and duplicate slashes in the path. The query is kept.
pub fn normalize_url(url: &str) -> Result<String, UrlError> {
    let parts = urlsplit(pycompat::py_strip(url))?;
    let scheme = parts.scheme.to_lowercase();
    let mut host = parts.hostname().unwrap_or_default().to_lowercase();
    if host.contains(':') {
        host = format!("[{host}]");
    }
    let mut netloc = host.clone();
    if let Some(port) = parts.port()? {
        if Some(port) != default_port(&scheme) {
            netloc = format!("{host}:{port}");
        }
    }
    if let Some(user) = parts.username().filter(|u| !u.is_empty()) {
        let mut cred = user.to_string();
        if let Some(pw) = parts.password().filter(|p| !p.is_empty()) {
            cred = format!("{cred}:{pw}");
        }
        netloc = format!("{cred}@{netloc}");
    }
    let path = normalize_path(&parts.path);
    Ok(urlunsplit(&scheme, &netloc, &path, &parts.query, ""))
}

/// [`normalize_url`] for a URL that has already been through it once (or is otherwise
/// known to split), where the error cannot happen.
pub fn norm(url: &str) -> String {
    normalize_url(url).unwrap_or_else(|_| url.to_string())
}

/// Collapse `//`, `.` and `..` while preserving a trailing slash, which is the primary
/// signal that an entry is a directory.
fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        return "/".into();
    }
    let trailing = path.ends_with('/');
    let mut collapsed = normpath(path);
    if collapsed == "." {
        collapsed = "/".into();
    }
    if trailing && !collapsed.ends_with('/') {
        collapsed.push('/');
    }
    if !collapsed.starts_with('/') {
        collapsed = format!("/{collapsed}");
    }
    collapsed
}

fn split(url: &str) -> pycompat::SplitResult {
    urlsplit(url).unwrap_or_default()
}

/// The lowercase host of `url`, without the port. Used for per-host politeness.
pub fn host_of(url: &str) -> String {
    split(url).hostname().unwrap_or_default().to_lowercase()
}

/// Host *and* port, as [`normalize_url`] renders it. Used for scope tests.
pub fn netloc_of(url: &str) -> String {
    split(&norm(url)).netloc
}

/// The directory `url` lives in, as an absolute URL ending in '/'.
pub fn dir_url(url: &str) -> Result<String, UrlError> {
    let parts = urlsplit(&normalize_url(url)?)?;
    let mut path = parts.path.clone();
    if !path.ends_with('/') {
        let cut = path.rfind('/').map(|i| i + 1).unwrap_or(0);
        path.truncate(cut);
        if path.is_empty() {
            path = "/".into();
        }
    }
    Ok(urlunsplit(&parts.scheme, &parts.netloc, &path, "", ""))
}

/// True if `candidate` sits at or below `base`'s directory, on the same host, compared
/// segment by segment on the decoded path.
pub fn is_within(base: &str, candidate: &str) -> bool {
    let (Ok(base_url), Ok(cand_url)) = (dir_url(base), normalize_url(candidate)) else {
        return false;
    };
    if split(&base_url).netloc != split(&cand_url).netloc {
        return false;
    }
    let base_segs = match_segments(&base_url);
    let cand = match_segments(&cand_url);
    cand.len() >= base_segs.len() && cand[..base_segs.len()] == base_segs[..]
}

/// True if `candidate` is the immediate parent directory of `base`, same host.
pub fn is_parent_dir(candidate: &str, base: &str) -> bool {
    if netloc_of(candidate) != netloc_of(base) {
        return false;
    }
    let base_segs = match_segments(&norm(base));
    let cand_segs = match_segments(&norm(candidate));
    cand_segs.len() + 1 == base_segs.len() && base_segs[..cand_segs.len()] == cand_segs[..]
}

/// True if two URLs name the same directory, trailing slash and encoding aside.
pub fn is_same_dir(a: &str, b: &str) -> bool {
    netloc_of(a) == netloc_of(b) && match_segments(a) == match_segments(b)
}

/// Decoded, non-empty path segments: the pieces of the on-disk tree. The decode happens
/// before the split, which is what makes `%2F` a level separator.
pub fn path_segments(url: &str) -> Vec<String> {
    unquote(&split(url).path)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Path segments as a *comparison* reads them: `+` is the space a form encoder meant.
pub fn match_segments(url: &str) -> Vec<String> {
    unquote_plus(&split(url).path)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// The identity two URLs share when they address the same thing: coarser than
/// [`normalize_url`], folding the trailing slash and every encoding difference.
pub fn dedup_key(url: &str) -> String {
    let normalized = norm(url);
    let parts = split(&normalized);
    let path = format!("/{}", match_segments(&normalized).join("/"));
    urlunsplit(&parts.scheme, &parts.netloc, &path, &parts.query, "")
}

/// The last path segment, decoded. None for a bare host root.
pub fn basename(url: &str) -> Option<String> {
    path_segments(url).pop()
}

/// How many path levels `candidate` sits below `base`. Negative if it is above.
pub fn depth_below(base: &str, candidate: &str) -> i64 {
    path_segments(candidate).len() as i64 - path_segments(base).len() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalisation_is_the_references() {
        assert_eq!(
            normalize_url("HTTP://Ex.ONION:80/a/./b/../c//d/").unwrap(),
            "http://ex.onion/a/c/d/"
        );
        assert_eq!(normalize_url("http://h").unwrap(), "http://h/");
        assert_eq!(
            normalize_url("http://h:8080/x#frag").unwrap(),
            "http://h:8080/x"
        );
        assert_eq!(normalize_url("http://[::1]:80/").unwrap(), "http://[::1]/");
        assert!(normalize_url("http://h:abc/").is_err());
    }

    #[test]
    fn scope_is_segment_aligned() {
        assert!(is_within("http://h/files/", "http://h/files/a/"));
        assert!(!is_within("http://h/files/", "http://h/files-old/"));
        // A base without its slash is read as the directory it sits in.
        assert!(is_within("http://h/files", "http://h/files-old/"));
        assert!(!is_within("http://h/files/", "http://h/"));
        assert!(is_parent_dir("http://h/a/b", "http://h/a/b/c/"));
        assert!(!is_parent_dir("http://h/x", "http://h/a/"));
        assert!(is_same_dir("http://h/a/b", "http://h/a/b/"));
        assert_eq!(dedup_key("http://h/TOK/a%2Fb/"), "http://h/TOK/a/b");
    }
}
