//! The slice of BeautifulSoup the strategies read pages with, over html5ever's tree.
//!
//! The reference parses HTML with bs4 over lxml (libxml2); this port parses with html5ever
//! (via `scraper`), which builds the tree a browser builds. On well-formed listing markup
//! the two agree; on broken markup they can differ, and `docs/development.md` lists the cases
//! the parity corpus found. Everything a strategy calls is here, named after the bs4 call
//! it stands for, so the strategy code reads like the Python it ports.
//!
//! XML (WebDAV, S3) gets its own small owned tree built with roxmltree, matched on local
//! names the way the reference matches `D:response` and `response` alike.

use ego_tree::NodeRef;
use pycompat::{py_isspace, py_strip};
use scraper::{ElementRef, Html, Node, Selector};

pub type N<'a> = NodeRef<'a, Node>;

/// Tags whose strings bs4 gives their own class, which `get_text` on any other tag skips.
const STRING_CONTAINERS: &[&str] = &["rt", "rp", "style", "script", "template"];

/// Parse a document as a browser with scripting *off* would: a crawler runs no scripts,
/// so a `<noscript>` block is markup (as lxml reads it), not raw text.
pub fn parse_html(body: &str) -> Html {
    use html5ever::tendril::TendrilSink;
    let opts = html5ever::driver::ParseOpts {
        tree_builder: html5ever::tree_builder::TreeBuilderOpts {
            scripting_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    html5ever::driver::parse_document(scraper::HtmlTreeSink::new(Html::new_document()), opts)
        .one(body)
}

/// The tag name, if this node is an element.
pub fn name<'a>(n: N<'a>) -> Option<&'a str> {
    n.value().as_element().map(|e| e.name())
}

pub fn is_tag(n: N, tag: &str) -> bool {
    name(n) == Some(tag)
}

/// `tag.get(attr)`: the attribute's value, when present.
pub fn attr<'a>(n: N<'a>, attr: &str) -> Option<&'a str> {
    n.value().as_element().and_then(|e| e.attr(attr))
}

/// `tag.get("class", [])`: bs4 splits multi-valued attributes on whitespace.
pub fn classes(n: N) -> Vec<String> {
    attr(n, "class")
        .map(|c| {
            c.split(py_isspace)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Every element below `n`, in document order (not `n` itself).
pub fn descendants<'a>(n: N<'a>) -> impl Iterator<Item = N<'a>> {
    n.descendants().skip(1).filter(|d| d.value().is_element())
}

/// `n.find_all(tag)`.
pub fn find_all<'a>(n: N<'a>, tag: &'a str) -> impl Iterator<Item = N<'a>> {
    descendants(n).filter(move |d| is_tag(*d, tag))
}

/// `n.find(tag)`.
pub fn find<'a>(n: N<'a>, tag: &'a str) -> Option<N<'a>> {
    find_all(n, tag).next()
}

/// `n.find_all(tag, ATTR=True)`: the attribute present, whatever its value.
pub fn find_all_with<'a>(n: N<'a>, tag: &'a str, with: &'a str) -> impl Iterator<Item = N<'a>> {
    find_all(n, tag).filter(move |d| attr(*d, with).is_some())
}

/// `n.find_parent([names])`: the nearest enclosing element with one of these names.
pub fn find_parent<'a>(n: N<'a>, names: &[&str]) -> Option<N<'a>> {
    n.ancestors()
        .find(|a| name(*a).is_some_and(|t| names.contains(&t)))
}

/// `n.parent`, which for a top-level element is the document itself.
pub fn parent<'a>(n: N<'a>) -> Option<N<'a>> {
    n.parent()
}

/// `n.select(css)`: matching elements below `n`, in document order.
pub fn select<'a>(n: N<'a>, sel: &'a Selector) -> impl Iterator<Item = N<'a>> {
    descendants(n).filter(move |d| ElementRef::wrap(*d).is_some_and(|e| sel.matches(&e)))
}

/// `n.select_one(css)`.
pub fn select_one<'a>(n: N<'a>, sel: &'a Selector) -> Option<N<'a>> {
    select(n, sel).next()
}

/// A CSS selector, or the reason it is not one (soupsieve raises at the same point).
pub fn selector(css: &str) -> Result<Selector, String> {
    Selector::parse(css).map_err(|e| format!("SelectorSyntaxError: {e:?}"))
}

fn container_of(n: N<'_>) -> Option<&'_ str> {
    n.ancestors()
        .filter_map(name)
        .find(|t| STRING_CONTAINERS.contains(t))
}

/// The strings `n.get_text()` collects, in document order.
fn strings<'a>(n: N<'a>) -> Vec<&'a str> {
    // A tag's "interesting" strings are its own class: Script for <script>, plain text
    // for everything else, so a <script>'s body never leaks into a row's text.
    let own = name(n).filter(|t| STRING_CONTAINERS.contains(t));
    n.descendants()
        .filter_map(|d| match d.value() {
            Node::Text(t) if container_of(d) == own => Some(&**t),
            _ => None,
        })
        .collect()
}

/// `n.get_text(sep, strip=strip)`.
pub fn get_text(n: N, sep: &str, strip: bool) -> String {
    let all = strings(n);
    if strip {
        all.into_iter()
            .map(py_strip)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(sep)
    } else {
        all.join(sep)
    }
}

/// `str(sibling)` for a node that is not a tag: its text (a comment's, too).
pub fn string_of(n: N<'_>) -> Option<&'_ str> {
    match n.value() {
        Node::Text(t) => Some(&**t),
        Node::Comment(c) => Some(&**c),
        _ => None,
    }
}

// ---------------------------------------------------------------- XML

/// An element of a parsed XML document, by lowercased local name.
#[derive(Debug, Clone, Default)]
pub struct XEl {
    pub local: String,
    pub children: Vec<XNode>,
}

#[derive(Debug, Clone)]
pub enum XNode {
    El(XEl),
    Text(String),
}

/// The document as a root holding the top element; empty when it does not parse.
pub fn parse_xml(body: &str) -> XEl {
    fn build(n: roxmltree::Node) -> XEl {
        XEl {
            local: n.tag_name().name().to_lowercase(),
            children: n
                .children()
                .filter_map(|c| {
                    if c.is_element() {
                        Some(XNode::El(build(c)))
                    } else if c.is_text() {
                        c.text().map(|t| XNode::Text(t.to_string()))
                    } else {
                        None
                    }
                })
                .collect(),
        }
    }
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    match roxmltree::Document::parse_with_options(body, opts) {
        Ok(doc) => XEl {
            local: String::new(),
            children: vec![XNode::El(build(doc.root_element()))],
        },
        Err(e) => {
            log::debug!("xml body does not parse: {e}");
            XEl::default()
        }
    }
}

impl XEl {
    /// Every descendant element whose local name is `name`'s, any prefix, any case.
    pub fn find_all(&self, name: &str) -> Vec<&XEl> {
        let wanted = name.rsplit(':').next().unwrap_or("").to_lowercase();
        let mut out = Vec::new();
        fn walk<'a>(e: &'a XEl, wanted: &str, out: &mut Vec<&'a XEl>) {
            for c in &e.children {
                if let XNode::El(child) = c {
                    if child.local == wanted {
                        out.push(child);
                    }
                    walk(child, wanted, out);
                }
            }
        }
        walk(self, &wanted, &mut out);
        out
    }

    pub fn find_one(&self, name: &str) -> Option<&XEl> {
        self.find_all(name).into_iter().next()
    }

    /// `tag.get_text(strip=True)`: every string stripped, joined with nothing.
    pub fn text_stripped(&self) -> String {
        let mut out = String::new();
        fn walk(e: &XEl, out: &mut String) {
            for c in &e.children {
                match c {
                    XNode::Text(t) => out.push_str(py_strip(t)),
                    XNode::El(child) => walk(child, out),
                }
            }
        }
        walk(self, &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_text_skips_scripts_styles_and_comments() {
        let doc = parse_html(
            "<html><head><title> Index of /x </title><style>p{}</style></head>\
             <body><h1>A <b>b</b><!-- c --><script>var z;</script></h1></body></html>",
        );
        let root = doc.tree.root();
        assert_eq!(get_text(find(root, "h1").unwrap(), " ", true), "A b");
        assert_eq!(
            get_text(find(root, "title").unwrap(), " ", true),
            "Index of /x"
        );
        let script = find(root, "script").unwrap();
        assert_eq!(get_text(script, "", false), "var z;");
    }

    #[test]
    fn xml_matches_local_names_whatever_the_prefix() {
        let x = parse_xml(
            "<D:multistatus xmlns:D=\"DAV:\"><D:response><D:href> /a/ </D:href></D:response>\
             <response xmlns=\"DAV:\"><href>/b</href></response></D:multistatus>",
        );
        let rows = x.find_all("d:response");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].find_one("href").unwrap().text_stripped(), "/a/");
        assert!(parse_xml("<not xml").find_all("x").is_empty());
    }
}
