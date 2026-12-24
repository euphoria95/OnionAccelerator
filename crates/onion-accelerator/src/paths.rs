//! Where a URL is saved, and how many URLs of a run would land on the same file.

use log::warn;
use percent_encoding::percent_decode_str;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// `urlparse(url)`'s netloc and path, which is all a local path is built from.
fn netloc_and_path(url: &str) -> (String, String) {
    let rest = match url.split_once("://") {
        Some((scheme, rest)) if !scheme.is_empty() => rest,
        _ => {
            return (
                String::new(),
                url.split(['?', '#']).next().unwrap_or("").to_string(),
            )
        }
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = rest[..end].to_string();
    let after = &rest[end..];
    let path = after.split(['?', '#']).next().unwrap_or("").to_string();
    (netloc, path)
}

/// `os.path.basename` on a URL path.
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

/// `os.path.splitext(path)[1]`: the last extension, ignoring leading dots of the name.
pub fn extension(path: &str) -> String {
    let name = basename(path);
    let stem_start = name.len() - name.trim_start_matches('.').len();
    match name[stem_start..].rfind('.') {
        Some(i) => name[stem_start + i..].to_string(),
        None => String::new(),
    }
}

/// The path of a URL, for the error-page check.
pub fn url_path(url: &str) -> String {
    netloc_and_path(url).1
}

static UNSAFE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"[\x00-\x1f/\\:*?"<>|]"#).expect("unsafe-character class")
});

/// One URL path segment, made safe to use as a filename.
pub fn safe_path_component(component: &str) -> String {
    if component == "." || component == ".." {
        return String::new();
    }
    let cleaned = UNSAFE.replace_all(component, "_");
    let cleaned = cleaned.trim_matches(['.', ' ']);
    cleaned.chars().take(120).collect()
}

/// `url_to_local_path`: `base_dir/<host>/<file>`, or with `preserve_path` the URL's
/// directories mirrored under the host.
///
/// The path is percent-decoded *before* it is split: a file manager addresses a nested
/// directory by encoding the separator into one segment, and `/TOK/dumps%2Fraw/part.bin`
/// is three levels, not two. Every component is sanitised after that, so an encoded `..`
/// served by a hostile onion is exposed to the check rather than hidden from it.
pub fn url_to_local_path(url: &str, base_dir: &str, preserve_path: bool) -> PathBuf {
    let (netloc, path) = netloc_and_path(url);
    let host = if netloc.is_empty() {
        "unknown".to_string()
    } else {
        netloc.replace(':', "_")
    };
    let base = Path::new(base_dir).join(host);
    if !preserve_path {
        let name = basename(&path);
        return base.join(if name.is_empty() { "index.html" } else { name });
    }
    let decoded = percent_decode_str(&path).decode_utf8_lossy().into_owned();
    let mut parts: Vec<String> = decoded
        .split('/')
        .filter(|p| !p.is_empty())
        .map(safe_path_component)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        parts.push("index.html".into());
    }
    parts.iter().fold(base, |acc, p| acc.join(p))
}

/// `os.path.relpath(path)` for a path already relative to the working directory.
fn relpath(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `_warn_on_path_collisions`: say up front how many URLs are about to overwrite each
/// other. Returns the number of URLs that would be lost.
pub fn warn_on_path_collisions(urls: &[String], preserve_path: bool, base_dir: &str) -> usize {
    let mut order: Vec<PathBuf> = Vec::new();
    let mut mapping: HashMap<PathBuf, Vec<&String>> = HashMap::new();
    for url in urls {
        let path = url_to_local_path(url, base_dir, preserve_path);
        let group = mapping.entry(path.clone()).or_default();
        if group.is_empty() {
            order.push(path);
        }
        group.push(url);
    }
    let clashes: Vec<&PathBuf> = order.iter().filter(|p| mapping[*p].len() > 1).collect();
    if clashes.is_empty() {
        return 0;
    }
    let lost: usize = clashes.iter().map(|p| mapping[*p].len() - 1).sum();
    warn!(
        "{lost} of {} URL(s) map onto {} already-taken local path(s) and will overwrite each other; only {} file(s) can survive.",
        urls.len(),
        clashes.len(),
        mapping.len()
    );
    if !preserve_path {
        warn!("Pass --preserve-path to mirror the remote directory tree under {base_dir}/<host>/ and keep all of them.");
    }
    for path in clashes.iter().take(5) {
        let group = &mapping[*path];
        warn!(
            "  {} <- {} URLs, e.g. {}",
            relpath(path),
            group.len(),
            group[0]
        );
    }
    if clashes.len() > 5 {
        warn!("  ... and {} more collision(s).", clashes.len() - 5);
    }
    lost
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_is_splitexts() {
        assert_eq!(extension("/a/b.tar.gz"), ".gz");
        assert_eq!(extension("/a/.bashrc"), "");
        assert_eq!(extension("/a/b"), "");
        assert_eq!(extension("/a/B.STEP"), ".STEP");
        assert_eq!(extension("/"), "");
    }

    #[test]
    fn the_flat_layout_names_by_host_and_basename() {
        assert_eq!(
            url_to_local_path(
                "http://example.onion:8080/a/b/file.zip?x=1",
                "downloads",
                false
            ),
            Path::new("downloads/example.onion_8080/file.zip")
        );
        assert_eq!(
            url_to_local_path("http://example.onion/", "downloads", false),
            Path::new("downloads/example.onion/index.html")
        );
    }
}
