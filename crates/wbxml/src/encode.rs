use crate::{CHARSET_UTF8, Element, Error, Node, PUBLIC_ID_UNKNOWN, VERSION_1_3, token};

/// Encodes an element tree as an ActiveSync WBXML document.
///
/// # Errors
///
/// Returns [`Error::InvalidTag`] for a tag outside 0x05..=0x3F and
/// [`Error::NulInText`] for text containing a NUL byte.
pub fn encode(root: &Element) -> Result<Vec<u8>, Error> {
    let mut out = vec![VERSION_1_3, PUBLIC_ID_UNKNOWN, CHARSET_UTF8, 0x00];
    let mut page: u8 = 0;
    write_element(&mut out, &mut page, root)?;
    Ok(out)
}

fn write_element(out: &mut Vec<u8>, page: &mut u8, el: &Element) -> Result<(), Error> {
    if !(0x05..=token::TAG_MASK).contains(&el.tag) {
        return Err(Error::InvalidTag(el.tag));
    }
    if el.page != *page {
        out.push(token::SWITCH_PAGE);
        out.push(el.page);
        *page = el.page;
    }
    if el.children.is_empty() {
        out.push(el.tag);
        return Ok(());
    }
    out.push(el.tag | token::HAS_CONTENT);
    for child in &el.children {
        match child {
            Node::Element(e) => write_element(out, page, e)?,
            Node::Text(t) => {
                if t.as_bytes().contains(&0) {
                    return Err(Error::NulInText);
                }
                out.push(token::STR_I);
                out.extend_from_slice(t.as_bytes());
                out.push(0);
            }
            Node::Opaque(b) => {
                out.push(token::OPAQUE);
                let len = u32::try_from(b.len()).map_err(|_| Error::TooLarge)?;
                write_mb_u32(out, len);
                out.extend_from_slice(b);
            }
        }
    }
    out.push(token::END);
    Ok(())
}

fn write_mb_u32(out: &mut Vec<u8>, mut value: u32) {
    let mut buf = [0u8; 5];
    let mut i = buf.len();
    loop {
        i -= 1;
        // Truncation is intended: we keep the low 7 bits.
        #[allow(clippy::cast_possible_truncation)]
        let low = (value & 0x7F) as u8;
        buf[i] = low | if i == buf.len() - 1 { 0 } else { 0x80 };
        value >>= 7;
        if value == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

#[cfg(test)]
mod tests {
    use super::write_mb_u32;

    #[test]
    fn mb_u32_matches_spec_examples() {
        let cases: [(u32, &[u8]); 4] = [
            (0, &[0x00]),
            (0x7F, &[0x7F]),
            (0x80, &[0x81, 0x00]),
            (0xA0, &[0x81, 0x20]),
        ];
        for (value, expected) in cases {
            let mut out = Vec::new();
            write_mb_u32(&mut out, value);
            assert_eq!(out, expected, "value {value:#x}");
        }
    }
}
