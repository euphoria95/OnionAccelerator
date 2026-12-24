//! One fetched page, in the form the strategies want to read it: crawler/listing/page.py.
//!
//! The soup, the XML tree and the JSON are each built at most once, on first use, and a
//! profile that matches on the body regex does not pay for a parse it never needed.

use super::dom::{self, XEl};
use super::model::PageRequest;
use crate::urlnorm::host_of;
use scraper::Html;
use serde_json::Value;
use std::cell::OnceCell;

/// A fetched body plus everything a profile may want to match against.
pub struct Page {
    pub url: String,
    pub body: String,
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub request: Option<PageRequest>,
    soup: OnceCell<Html>,
    xml: OnceCell<XEl>,
    json: OnceCell<Option<Value>>,
}

impl Page {
    pub fn new(url: &str, body: &str) -> Page {
        Page {
            url: url.to_string(),
            body: body.to_string(),
            status: 200,
            content_type: String::new(),
            headers: Vec::new(),
            request: None,
            soup: OnceCell::new(),
            xml: OnceCell::new(),
            json: OnceCell::new(),
        }
    }

    pub fn with_content_type(mut self, content_type: &str) -> Page {
        self.content_type = content_type.to_string();
        self
    }

    pub fn with_status(mut self, status: u16) -> Page {
        self.status = status;
        self
    }

    pub fn with_request(mut self, request: PageRequest) -> Page {
        self.request = Some(request);
        self
    }

    pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Page {
        self.headers = headers;
        self
    }

    pub fn host(&self) -> String {
        host_of(&self.url)
    }

    /// The body parsed as HTML, whatever it claims to be.
    pub fn soup(&self) -> &Html {
        self.soup.get_or_init(|| dom::parse_html(&self.body))
    }

    /// The body parsed as XML: for WebDAV's PROPFIND and S3's bucket listings.
    pub fn xml(&self) -> &XEl {
        self.xml.get_or_init(|| dom::parse_xml(&self.body))
    }

    /// The body parsed as JSON, or None if it is not JSON.
    pub fn json(&self) -> Option<&Value> {
        self.json
            .get_or_init(|| serde_json::from_str(&self.body).ok())
            .as_ref()
    }

    /// One response header, case-insensitively, or "".
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }
}
