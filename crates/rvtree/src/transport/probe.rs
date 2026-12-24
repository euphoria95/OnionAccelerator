//! Up-front capability probe for a remote URL.

use super::{Headers, Transport, GATE_HEADER};
use crate::error::Result;

#[derive(Debug, Clone)]
pub struct Capabilities {
    pub url: String,
    pub size: u64,
    pub accepts_ranges: bool,
    pub multirange: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub server: Option<String>,
    pub content_type: Option<String>,
    /// Every header the entity came with, so a caller that already paid for this probe
    /// does not pay again to identify the format from Content-Disposition.
    pub headers: Headers,
    /// True when the URL only gave up its bytes after a proof-of-work challenge. It
    /// explains both the extra round trips and, usually, why `accepts_ranges` is false.
    pub gated: bool,
}

pub fn probe(transport: &Transport, url: &str, check_multirange: bool) -> Result<Capabilities> {
    let (size, headers) = transport.head_like(url)?;
    let accepts = headers
        .get("accept-ranges")
        .is_some_and(|v| v.to_lowercase() == "bytes")
        || headers.contains_key("content-range");
    let mut caps = Capabilities {
        url: url.to_string(),
        size,
        accepts_ranges: accepts,
        multirange: false,
        etag: headers.get("etag").cloned(),
        last_modified: headers.get("last-modified").cloned(),
        server: headers.get("server").cloned(),
        content_type: headers.get("content-type").cloned(),
        gated: headers.contains_key(GATE_HEADER),
        headers,
    };
    if check_multirange && accepts {
        caps.multirange = transport.supports_multirange(url, size);
    }
    Ok(caps)
}
