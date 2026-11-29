//! WBXML 1.3 codec for Exchange ActiveSync.
//!
//! ActiveSync uses a narrow subset of WBXML (see MS-ASWBXML):
//! version 1.3, public id 1 (unknown), charset UTF-8, an empty string table,
//! no attributes, and only the global tokens `SWITCH_PAGE`, `END`, `STR_I`
//! and `OPAQUE`. This crate implements exactly that subset and rejects
//! everything else, which keeps the attack surface small.
//!
//! The codec is code-page agnostic: an element is identified by its
//! `(page, token)` pair. Code page tables live in a separate layer.

mod decode;
mod encode;
mod error;

pub use decode::{Limits, decode, decode_with_limits};
pub use encode::encode;
pub use error::Error;

/// WBXML version 1.3.
pub const VERSION_1_3: u8 = 0x03;
/// Public identifier "unknown", as used by ActiveSync.
pub const PUBLIC_ID_UNKNOWN: u8 = 0x01;
/// IANA MIBenum for UTF-8.
pub const CHARSET_UTF8: u8 = 0x6A;

pub(crate) mod token {
    pub const SWITCH_PAGE: u8 = 0x00;
    pub const END: u8 = 0x01;
    pub const STR_I: u8 = 0x03;
    pub const OPAQUE: u8 = 0xC3;
    /// Bit set on a tag token when the element has content.
    pub const HAS_CONTENT: u8 = 0x40;
    /// Bit set on a tag token when the element has attributes (unsupported).
    pub const HAS_ATTRIBUTES: u8 = 0x80;
    /// Mask for the tag identity within a code page.
    pub const TAG_MASK: u8 = 0x3F;
}

/// A WBXML element: a tag from a code page, plus its children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Code page number (0..=255).
    pub page: u8,
    /// Tag token within the page (0x05..=0x3F).
    pub tag: u8,
    /// Child nodes, in document order.
    pub children: Vec<Node>,
}

/// A node inside an element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    /// A nested element.
    Element(Element),
    /// Inline UTF-8 text (`STR_I`).
    Text(String),
    /// Opaque binary data (`OPAQUE`), e.g. MIME content or sync keys.
    Opaque(Vec<u8>),
}

impl Element {
    /// Creates an element with no children.
    #[must_use]
    pub const fn new(page: u8, tag: u8) -> Self {
        Self {
            page,
            tag,
            children: Vec::new(),
        }
    }

    /// Adds a child node and returns the element, for builder-style use.
    #[must_use]
    pub fn with(mut self, child: impl Into<Node>) -> Self {
        self.children.push(child.into());
        self
    }

    /// Returns the concatenated text content of direct text children.
    #[must_use]
    pub fn text(&self) -> Option<String> {
        let mut out: Option<String> = None;
        for child in &self.children {
            if let Node::Text(t) = child {
                out.get_or_insert_with(String::new).push_str(t);
            }
        }
        out
    }

    /// Iterates over direct child elements.
    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|c| match c {
            Node::Element(e) => Some(e),
            _ => None,
        })
    }

    /// Returns the first direct child element with the given page and tag.
    #[must_use]
    pub fn child(&self, page: u8, tag: u8) -> Option<&Element> {
        self.elements().find(|e| e.page == page && e.tag == tag)
    }
}

impl From<Element> for Node {
    fn from(e: Element) -> Self {
        Self::Element(e)
    }
}

impl From<&str> for Node {
    fn from(s: &str) -> Self {
        Self::Text(s.to_owned())
    }
}

impl From<String> for Node {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<Vec<u8>> for Node {
    fn from(b: Vec<u8>) -> Self {
        Self::Opaque(b)
    }
}
