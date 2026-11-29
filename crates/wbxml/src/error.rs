use std::fmt;

/// Errors returned by the WBXML decoder and encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Input ended before the document was complete.
    UnexpectedEof,
    /// Unsupported WBXML version byte.
    UnsupportedVersion(u8),
    /// Unsupported charset; ActiveSync requires UTF-8.
    UnsupportedCharset(u32),
    /// A non-empty string table; ActiveSync never uses one.
    StringTableNotSupported,
    /// A multi-byte integer was longer than 5 bytes or overflowed `u32`.
    InvalidMultiByteInt,
    /// A token this subset does not support (attributes, entities, extensions…).
    UnsupportedToken(u8),
    /// An `END` token with no open element, or a document without a root.
    UnbalancedEnd,
    /// Bytes remained after the root element closed.
    TrailingData,
    /// Text that is not valid UTF-8.
    InvalidUtf8,
    /// Text containing a NUL byte, which `STR_I` cannot carry.
    NulInText,
    /// Nesting deeper than the configured limit.
    TooDeep,
    /// A string or opaque block larger than the configured limit.
    TooLarge,
    /// Tag token outside the valid range 0x05..=0x3F.
    InvalidTag(u8),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of WBXML input"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported WBXML version 0x{v:02x}"),
            Self::UnsupportedCharset(c) => write!(f, "unsupported charset {c}"),
            Self::StringTableNotSupported => f.write_str("string table is not supported"),
            Self::InvalidMultiByteInt => f.write_str("invalid multi-byte integer"),
            Self::UnsupportedToken(t) => write!(f, "unsupported WBXML token 0x{t:02x}"),
            Self::UnbalancedEnd => f.write_str("unbalanced END token"),
            Self::TrailingData => f.write_str("trailing data after root element"),
            Self::InvalidUtf8 => f.write_str("text is not valid UTF-8"),
            Self::NulInText => f.write_str("text contains a NUL byte"),
            Self::TooDeep => f.write_str("element nesting exceeds limit"),
            Self::TooLarge => f.write_str("string or opaque data exceeds limit"),
            Self::InvalidTag(t) => write!(f, "invalid tag token 0x{t:02x}"),
        }
    }
}

impl std::error::Error for Error {}
