//! `--mode index fetch`'s hooks: what the index cannot do alone, supplied by the program.
//! OnionAccelerator.py's `IndexHooks`.
//!
//! Endpoints are resolved once, on first use, the way tree and crawl resolve them (--socks,
//! --external, the farm probe, a local client): an action that only reads the index never
//! opens a socket. The engine options are the ones the download modes take, so
//! '--piece-size 8M --circuits-per-endpoint 4 fetch --min-score 70' means what it says.

use crate::config::DOWNLOAD_DIR;
use crate::{download, logging, proxies, tree};
use index::fetch::{Engine, FetchResult};
use std::cell::OnceCell;
use std::path::Path;

pub struct IndexHooks<'a> {
    pub external: bool,
    pub test_url: Option<&'a str>,
    pub socks: Option<&'a [String]>,
    pub base_port: u16,
    pub count: usize,
    pub retries: usize,
    pub piece_size: u64,
    pub fresh: bool,
    pub circuits_per_endpoint: usize,
    proxies: OnceCell<Result<Vec<String>, String>>,
}

impl<'a> IndexHooks<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        external: bool,
        test_url: Option<&'a str>,
        socks: Option<&'a [String]>,
        base_port: u16,
        count: usize,
        retries: usize,
        piece_size: u64,
        fresh: bool,
        circuits_per_endpoint: usize,
    ) -> IndexHooks<'a> {
        IndexHooks {
            external,
            test_url,
            socks,
            base_port,
            count,
            retries,
            piece_size,
            fresh,
            circuits_per_endpoint,
            proxies: OnceCell::new(),
        }
    }

    /// The SOCKS endpoints, resolved on first use; an error if there are none.
    fn endpoints(&self, urls: &[String]) -> Result<Vec<String>, String> {
        self.proxies
            .get_or_init(|| {
                let found = proxies::resolve_crawl_endpoints(
                    self.socks,
                    self.external,
                    self.test_url,
                    self.base_port,
                    self.count,
                    urls,
                );
                if found.is_empty() {
                    Err(
                        "no usable SOCKS5 proxy: start a farm, or pass --socks host:port or \
                         --external"
                            .to_string(),
                    )
                } else {
                    Ok(found)
                }
            })
            .clone()
    }
}

impl Engine for IndexHooks<'_> {
    fn download(&self, urls: &[String], preserve_path: bool) -> Result<Vec<FetchResult>, String> {
        let proxies = self.endpoints(urls)?;
        let plan = download::Plan {
            retries: self.retries,
            preserve_path,
            piece_size: self.piece_size,
            fresh: self.fresh,
            circuits_per_endpoint: self.circuits_per_endpoint.max(1),
            sink: None,
            job_id: Some(logging::job_id().to_string()),
        };
        Ok(download::multi_download_mode(urls, &proxies, &plan)
            .into_iter()
            .map(|r| FetchResult {
                url: r.url,
                ok: r.ok,
                reason: r.reason,
                custody: r.custody,
            })
            .collect())
    }

    fn extract(
        &self,
        archive_url: &str,
        member: &str,
        dest: &Path,
        max_fetch_mib: i64,
    ) -> Result<bool, String> {
        // `extract` does not replace a file unless forced, and forcing it would lift the limit
        // too. Fetching again (--again) is meant to replace: do that part here.
        let fresh = format!("{}.new", dest.display());
        let _ = std::fs::remove_file(&fresh);
        let endpoints = self.endpoints(&[archive_url.to_string()])?;
        let rv_args = [
            "extract".to_string(),
            archive_url.to_string(),
            member.to_string(),
            "-o".to_string(),
            fresh.clone(),
            "--max-fetch".to_string(),
            max_fetch_mib.to_string(),
        ];
        let code = tree::tree_mode(&rv_args, &endpoints, self.retries, None);
        if code == 0 {
            std::fs::rename(&fresh, dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        }
        Ok(code == 0)
    }

    fn out_dir(&self) -> String {
        DOWNLOAD_DIR.to_string()
    }
}
