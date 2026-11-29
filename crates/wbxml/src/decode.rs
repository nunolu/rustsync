use crate::{CHARSET_UTF8, Element, Error, Node, VERSION_1_3, token};

/// Resource limits applied while decoding untrusted input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum element nesting depth.
    pub max_depth: usize,
    /// Maximum size in bytes of a single string or opaque block.
    pub max_blob: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 64,
            max_blob: 64 * 1024 * 1024,
        }
    }
}

/// Decodes an ActiveSync WBXML document with default [`Limits`].
///
/// # Errors
///
/// Returns an [`Error`] if the input is malformed or uses WBXML features
/// outside the ActiveSync subset.
pub fn decode(input: &[u8]) -> Result<Element, Error> {
    decode_with_limits(input, Limits::default())
}

/// Decodes an ActiveSync WBXML document with explicit [`Limits`].
///
/// # Errors
///
/// Returns an [`Error`] if the input is malformed, uses WBXML features
/// outside the ActiveSync subset, or exceeds `limits`.
pub fn decode_with_limits(input: &[u8], limits: Limits) -> Result<Element, Error> {
    let mut r = Reader { input, pos: 0 };
    r.header()?;

    let mut page: u8 = 0;
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;

    while r.pos < input.len() {
        if root.is_some() {
            return Err(Error::TrailingData);
        }
        let tok = r.byte()?;
        match tok {
            token::SWITCH_PAGE => page = r.byte()?,
            token::END => {
                let done = stack.pop().ok_or(Error::UnbalancedEnd)?;
                attach(&mut stack, &mut root, done);
            }
            token::STR_I => {
                let text = r.inline_string(limits.max_blob)?;
                let parent = stack.last_mut().ok_or(Error::UnsupportedToken(tok))?;
                parent.children.push(Node::Text(text));
            }
            token::OPAQUE => {
                let len = usize::try_from(r.mb_u32()?).map_err(|_| Error::TooLarge)?;
                if len > limits.max_blob {
                    return Err(Error::TooLarge);
                }
                let data = r.take(len)?.to_vec();
                let parent = stack.last_mut().ok_or(Error::UnsupportedToken(tok))?;
                parent.children.push(Node::Opaque(data));
            }
            t if t & token::HAS_ATTRIBUTES != 0 => return Err(Error::UnsupportedToken(t)),
            t => {
                let tag = t & token::TAG_MASK;
                if tag < 0x05 {
                    return Err(Error::UnsupportedToken(t));
                }
                let el = Element::new(page, tag);
                if t & token::HAS_CONTENT != 0 {
                    if stack.len() >= limits.max_depth {
                        return Err(Error::TooDeep);
                    }
                    stack.push(el);
                } else {
                    attach(&mut stack, &mut root, el);
                }
            }
        }
    }

    if !stack.is_empty() {
        return Err(Error::UnexpectedEof);
    }
    root.ok_or(Error::UnexpectedEof)
}

fn attach(stack: &mut [Element], root: &mut Option<Element>, el: Element) {
    match stack.last_mut() {
        Some(parent) => parent.children.push(Node::Element(el)),
        None => *root = Some(el),
    }
}

struct Reader<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8, Error> {
        let b = *self.input.get(self.pos).ok_or(Error::UnexpectedEof)?;
        self.pos += 1;
        Ok(b)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(len).ok_or(Error::UnexpectedEof)?;
        let slice = self.input.get(self.pos..end).ok_or(Error::UnexpectedEof)?;
        self.pos = end;
        Ok(slice)
    }

    /// Reads a WBXML `mb_u_int32` (big-endian base-128, at most 5 bytes).
    fn mb_u32(&mut self) -> Result<u32, Error> {
        let mut value: u32 = 0;
        for _ in 0..5 {
            let b = self.byte()?;
            value = value
                .checked_mul(128)
                .and_then(|v| v.checked_add(u32::from(b & 0x7F)))
                .ok_or(Error::InvalidMultiByteInt)?;
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(Error::InvalidMultiByteInt)
    }

    fn header(&mut self) -> Result<(), Error> {
        let version = self.byte()?;
        if version != VERSION_1_3 {
            return Err(Error::UnsupportedVersion(version));
        }
        let public_id = self.mb_u32()?;
        if public_id == 0 {
            // Public id given as a string-table index; we have no string table.
            return Err(Error::StringTableNotSupported);
        }
        let charset = self.mb_u32()?;
        if charset != u32::from(CHARSET_UTF8) {
            return Err(Error::UnsupportedCharset(charset));
        }
        if self.mb_u32()? != 0 {
            return Err(Error::StringTableNotSupported);
        }
        Ok(())
    }

    fn inline_string(&mut self, max: usize) -> Result<String, Error> {
        let rest = self.input.get(self.pos..).ok_or(Error::UnexpectedEof)?;
        let nul = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::UnexpectedEof)?;
        if nul > max {
            return Err(Error::TooLarge);
        }
        let s = std::str::from_utf8(&rest[..nul]).map_err(|_| Error::InvalidUtf8)?;
        self.pos += nul + 1;
        Ok(s.to_owned())
    }
}
