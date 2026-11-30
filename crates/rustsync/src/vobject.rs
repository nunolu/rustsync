//! vCard (RFC 6350, 2426) and iCalendar (RFC 5545) text: content lines,
//! parameters, components, escaping and line folding.
//!
//! Both formats share one syntax: `BEGIN:X` ... `END:X` blocks of content
//! lines `[group.]NAME[;PARAM=v,...]:value`, folded at 75 octets. The parser
//! keeps values raw (still escaped), so that a property rustsync does not
//! understand is written back exactly as it came. The input comes from the
//! DAV server and from other clients (Roundcube, Thunderbird), so it is
//! untrusted: size, line, nesting and component limits apply.
//!
//! The quirks handled follow Z-Push 2.7.7 `backend/carddav/carddav.php`
//! (`ParseFromVCard`): CR/LF variants, NUL bytes, groups, vCard 2.1 bare
//! type parameters (`TEL;CELL:`) and quoted-printable values with soft
//! line breaks.

use std::fmt::Write as _;

/// Largest object accepted (a contact with a photo, a calendar with many
/// exceptions).
pub const MAX_INPUT: usize = 8 * 1024 * 1024;
/// Most content lines in one object.
const MAX_LINES: usize = 50_000;
/// Deepest component nesting (VCALENDAR > VEVENT > VALARM is 3).
const MAX_DEPTH: usize = 8;
/// Most parameters on one property.
const MAX_PARAMS: usize = 64;

/// Why text could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VObjectError {
    /// The input is larger than [`MAX_INPUT`] or has too many lines.
    TooLarge,
    /// Components are nested deeper than allowed.
    TooDeep,
    /// `END` without a matching `BEGIN`, or a missing `END`.
    Unbalanced,
    /// No component at all.
    Empty,
    /// A `BEGIN` without a usable component name (RFC 5545 3.1: an
    /// IANA or X- name of letters, digits and dashes).
    InvalidName,
}

impl std::fmt::Display for VObjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "object too large",
            Self::TooDeep => "components nested too deeply",
            Self::Unbalanced => "unbalanced BEGIN/END",
            Self::Empty => "no component",
            Self::InvalidName => "invalid component name",
        })
    }
}

impl std::error::Error for VObjectError {}

/// A property parameter, e.g. `TYPE=work,voice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    /// Upper-cased name.
    pub name: String,
    /// Values, unquoted.
    pub values: Vec<String>,
}

/// One content line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Property {
    /// Group prefix (`item1` in `item1.TEL`), as written.
    pub group: Option<String>,
    /// Upper-cased name.
    pub name: String,
    /// Parameters in order.
    pub params: Vec<Param>,
    /// The raw value, still escaped.
    pub value: String,
}

/// A `BEGIN`/`END` block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Component {
    /// Upper-cased name, e.g. `VCARD`.
    pub name: String,
    /// Properties in order.
    pub props: Vec<Property>,
    /// Nested components in order.
    pub children: Vec<Component>,
}

impl Property {
    /// A property without parameters; `value` is escaped as text.
    #[must_use]
    pub fn text(name: &str, value: &str) -> Self {
        Self {
            group: None,
            name: name.to_owned(),
            params: Vec::new(),
            value: escape(value),
        }
    }

    /// A property with a raw (already escaped or structured) value.
    #[must_use]
    pub fn raw(name: &str, value: &str) -> Self {
        Self {
            group: None,
            name: name.to_owned(),
            params: Vec::new(),
            value: value.to_owned(),
        }
    }

    /// Adds a parameter.
    #[must_use]
    pub fn with_param(mut self, name: &str, values: &[&str]) -> Self {
        self.params.push(Param {
            name: name.to_owned(),
            values: values.iter().map(|v| (*v).to_owned()).collect(),
        });
        self
    }

    /// The first parameter named `name` (upper case).
    #[must_use]
    pub fn param(&self, name: &str) -> Option<&Param> {
        self.params.iter().find(|p| p.name == name)
    }

    /// The first value of parameter `name`.
    #[must_use]
    pub fn param_value(&self, name: &str) -> Option<&str> {
        self.param(name)
            .and_then(|p| p.values.first())
            .map(String::as_str)
    }

    /// Whether a `TYPE` parameter lists `t` (case-insensitive).
    #[must_use]
    pub fn has_type(&self, t: &str) -> bool {
        self.params
            .iter()
            .filter(|p| p.name == "TYPE")
            .flat_map(|p| &p.values)
            .flat_map(|v| v.split(','))
            .any(|v| v.trim().eq_ignore_ascii_case(t))
    }

    /// The value decoded as text: quoted-printable or base64 decoded where
    /// the `ENCODING` parameter says so, otherwise unescaped.
    #[must_use]
    pub fn decoded(&self) -> String {
        match self.encoding() {
            Encoding::QuotedPrintable => {
                String::from_utf8_lossy(&quoted_printable(&self.value)).into_owned()
            }
            Encoding::Base64 => String::from_utf8_lossy(&self.binary().unwrap_or_default()).into(),
            Encoding::None => unescape(&self.value),
        }
    }

    /// The components of a structured value (`N`, `ADR`), split on
    /// unescaped `;` and unescaped.
    #[must_use]
    pub fn parts(&self) -> Vec<String> {
        let value = match self.encoding() {
            Encoding::QuotedPrintable => {
                String::from_utf8_lossy(&quoted_printable(&self.value)).into_owned()
            }
            _ => self.value.clone(),
        };
        split_unescaped(&value, ';')
            .into_iter()
            .map(|p| unescape(&p))
            .collect()
    }

    /// The items of a list value (`CATEGORIES`), split on unescaped `,`.
    #[must_use]
    pub fn list(&self) -> Vec<String> {
        split_unescaped(&self.value, ',')
            .into_iter()
            .map(|p| unescape(&p).trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect()
    }

    /// Binary content: base64 with `ENCODING=b` (vCard 3), or a `data:`
    /// URI (vCard 4).
    #[must_use]
    pub fn binary(&self) -> Option<Vec<u8>> {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD;
        let clean = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
        if self.encoding() == Encoding::Base64 {
            return b64.decode(clean(&self.value)).ok();
        }
        let rest = self.value.strip_prefix("data:")?;
        let (meta, data) = rest.split_once(',')?;
        if meta.ends_with(";base64") {
            b64.decode(clean(data)).ok()
        } else {
            None
        }
    }

    fn encoding(&self) -> Encoding {
        match self.param_value("ENCODING").map(str::to_ascii_uppercase) {
            Some(e) if e == "QUOTED-PRINTABLE" || e == "Q" => Encoding::QuotedPrintable,
            Some(e) if e == "B" || e == "BASE64" => Encoding::Base64,
            _ => Encoding::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    None,
    QuotedPrintable,
    Base64,
}

impl Component {
    /// An empty component.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            ..Self::default()
        }
    }

    /// The first property named `name` (upper case).
    #[must_use]
    pub fn prop(&self, name: &str) -> Option<&Property> {
        self.props.iter().find(|p| p.name == name)
    }

    /// Every property named `name`.
    pub fn props_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Property> + 'a {
        self.props.iter().filter(move |p| p.name == name)
    }

    /// The decoded text of the first property named `name`, if not empty.
    #[must_use]
    pub fn text_of(&self, name: &str) -> Option<String> {
        self.prop(name)
            .map(Property::decoded)
            .filter(|t| !t.trim().is_empty())
    }

    /// Nested components named `name`.
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Component> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// Writes the component as folded text with CRLF line ends.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out);
        out
    }

    fn write_to(&self, out: &mut String) {
        fold_into(out, &format!("BEGIN:{}", self.name));
        for p in &self.props {
            let mut line = String::new();
            if let Some(g) = &p.group {
                line.push_str(g);
                line.push('.');
            }
            line.push_str(&p.name);
            for param in &p.params {
                let _ = write!(line, ";{}=", param.name);
                for (i, v) in param.values.iter().enumerate() {
                    if i > 0 {
                        line.push(',');
                    }
                    // Quotes cannot be escaped in a parameter: drop them.
                    let v = v.replace(['"', '\r', '\n'], "");
                    if v.contains([':', ';', ',']) {
                        let _ = write!(line, "\"{v}\"");
                    } else {
                        line.push_str(&v);
                    }
                }
            }
            line.push(':');
            line.push_str(&p.value.replace(['\r', '\n'], ""));
            if is_quoted_printable_line(&line) {
                // A soft line break at the end would join the next line.
                while line.ends_with('=') {
                    line.pop();
                }
            }
            fold_into(out, &line);
        }
        for c in &self.children {
            c.write_to(out);
        }
        fold_into(out, &format!("END:{}", self.name));
    }
}

/// Appends `line` folded at 75 octets (RFC 5545 3.1), never inside a
/// UTF-8 sequence.
fn fold_into(out: &mut String, line: &str) {
    let mut width = 0;
    for c in line.chars() {
        let len = c.len_utf8();
        if width + len > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(c);
        width += len;
    }
    out.push_str("\r\n");
}

/// Parses every top-level component of `text`.
///
/// # Errors
///
/// Returns [`VObjectError`] if the text breaks a limit, components do not
/// balance, or there is no component.
pub fn parse_all(text: &str) -> Result<Vec<Component>, VObjectError> {
    if text.len() > MAX_INPUT {
        return Err(VObjectError::TooLarge);
    }
    let lines = unfold(text)?;
    let mut stack: Vec<Component> = Vec::new();
    let mut done = Vec::new();
    for line in &lines {
        let Some(prop) = parse_line(line) else {
            continue;
        };
        if prop.name == "BEGIN" {
            if stack.len() >= MAX_DEPTH {
                return Err(VObjectError::TooDeep);
            }
            let name = prop.value.trim();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return Err(VObjectError::InvalidName);
            }
            stack.push(Component::new(&name.to_ascii_uppercase()));
        } else if prop.name == "END" {
            let Some(c) = stack.pop() else {
                return Err(VObjectError::Unbalanced);
            };
            if !c.name.eq_ignore_ascii_case(prop.value.trim()) {
                return Err(VObjectError::Unbalanced);
            }
            match stack.last_mut() {
                Some(parent) => parent.children.push(c),
                None => done.push(c),
            }
        } else if let Some(c) = stack.last_mut() {
            c.props.push(prop);
        }
        // Lines outside any component are ignored.
    }
    if !stack.is_empty() {
        return Err(VObjectError::Unbalanced);
    }
    if done.is_empty() {
        return Err(VObjectError::Empty);
    }
    Ok(done)
}

/// Parses the first top-level component of `text`.
///
/// # Errors
///
/// As [`parse_all`].
pub fn parse(text: &str) -> Result<Component, VObjectError> {
    parse_all(text)?
        .into_iter()
        .next()
        .ok_or(VObjectError::Empty)
}

/// Joins folded lines. A quoted-printable line ending in `=` continues on
/// the next line (vCard 2.1 soft line breaks).
fn unfold(text: &str) -> Result<Vec<String>, VObjectError> {
    let text = text.replace('\0', "");
    let mut lines: Vec<String> = Vec::new();
    let mut qp_continues = false;
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = raw.strip_prefix([' ', '\t'])
            && let Some(last) = lines.last_mut()
        {
            // A folded line: what ends the property is its last piece.
            last.push_str(rest);
        } else if qp_continues && let Some(last) = lines.last_mut() {
            last.pop();
            last.push_str(raw);
        } else {
            if raw.trim().is_empty() {
                continue;
            }
            if lines.len() >= MAX_LINES {
                return Err(VObjectError::TooLarge);
            }
            lines.push(raw.to_owned());
        }
        let last = lines.last().map_or("", String::as_str);
        qp_continues = last.ends_with('=') && is_quoted_printable_line(last);
    }
    Ok(lines)
}

fn is_quoted_printable_line(line: &str) -> bool {
    let head = line.split(':').next().unwrap_or_default();
    head.to_ascii_uppercase().contains("QUOTED-PRINTABLE")
}

/// Splits a content line into a property; `None` for lines without `:`.
fn parse_line(line: &str) -> Option<Property> {
    // The name and parameters end at the first ':' outside quotes.
    let mut in_quotes = false;
    let mut colon = None;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = (&line[..colon], &line[colon + 1..]);
    let mut pieces = split_params(head).into_iter();
    let full_name = pieces.next()?.trim().to_owned();
    if full_name.is_empty() {
        return None;
    }
    let (group, name) = match full_name.rsplit_once('.') {
        Some((g, n)) => (Some(g.to_owned()), n.to_ascii_uppercase()),
        None => (None, full_name.to_ascii_uppercase()),
    };
    let mut params: Vec<Param> = Vec::new();
    for piece in pieces.take(MAX_PARAMS) {
        // vCard 2.1: `TEL;CELL;VOICE:` means TYPE=CELL,VOICE; a bare
        // encoding name is ENCODING.
        let (pname, pvalue) = if let Some((n, v)) = piece.split_once('=') {
            (n.trim().to_ascii_uppercase(), v)
        } else {
            let v = piece.trim();
            let upper = v.to_ascii_uppercase();
            let name = if matches!(
                upper.as_str(),
                "QUOTED-PRINTABLE" | "BASE64" | "8BIT" | "7BIT"
            ) {
                "ENCODING"
            } else {
                "TYPE"
            };
            (name.to_owned(), v)
        };
        let values = split_param_values(pvalue);
        match params.iter_mut().find(|p| p.name == pname) {
            Some(p) => p.values.extend(values),
            None => params.push(Param {
                name: pname,
                values,
            }),
        }
    }
    Some(Property {
        group,
        name,
        params,
        value: value.to_owned(),
    })
}

/// Splits `NAME;P1=a;P2="x;y"` on `;` outside quotes.
fn split_params(head: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    for (i, c) in head.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                out.push(&head[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&head[start..]);
    out
}

/// Splits `a,"b,c",d` into unquoted values.
fn split_param_values(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in v.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out.into_iter().filter(|s| !s.is_empty()).collect()
}

/// Splits on `sep` where it is not escaped with a backslash.
fn split_unescaped(s: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            cur.push(c);
            if let Some(n) = chars.next() {
                cur.push(n);
            }
        } else if c == sep {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

/// Escapes text for a property value (RFC 6350 3.4, RFC 5545 3.3.11).
#[must_use]
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

/// Undoes [`escape`]; `\N` is a newline too.
#[must_use]
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(o) => out.push(o),
            None => out.push('\\'),
        }
    }
    out
}

fn quoted_printable(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'='
            && let Some(hex) = b.get(i + 1..i + 3)
            && let Ok(h) = std::str::from_utf8(hex)
            && let Ok(v) = u8::from_str_radix(h, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Component, Property, VObjectError, escape, parse, parse_all, unescape};

    #[test]
    fn parses_folded_grouped_and_typed_lines() {
        let text = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Nuno\r\n  Rodrigues\r\n\
                    item1.TEL;type=CELL;type=pref:+352 1\r\nitem1.X-ABLabel:mobile\r\n\
                    NOTE:a\\, b\\nc\\;d\r\nN:Rodrigues;Nuno;;;\r\n\
                    X-X;Q=\"a:b;c\":v\r\nEND:VCARD\r\n";
        let c = parse(text).unwrap();
        assert_eq!(c.name, "VCARD");
        assert_eq!(c.text_of("FN").unwrap(), "Nuno Rodrigues");
        let tel = c.prop("TEL").unwrap();
        assert_eq!(tel.group.as_deref(), Some("item1"));
        assert!(tel.has_type("cell") && tel.has_type("PREF") && !tel.has_type("home"));
        assert_eq!(c.text_of("NOTE").unwrap(), "a, b\nc;d");
        assert_eq!(
            c.prop("N").unwrap().parts(),
            ["Rodrigues", "Nuno", "", "", ""]
        );
        assert_eq!(c.prop("X-X").unwrap().param_value("Q"), Some("a:b;c"));
        assert_eq!(c.prop("X-X").unwrap().value, "v");
    }

    #[test]
    fn vcard21_bare_types_and_quoted_printable() {
        let text = "BEGIN:VCARD\nVERSION:2.1\nTEL;WORK;FAX:123\n\
                    NOTE;ENCODING=QUOTED-PRINTABLE;CHARSET=UTF-8:caf=C3=A9 =\nau lait\nEND:VCARD";
        let c = parse(text).unwrap();
        assert!(c.prop("TEL").unwrap().has_type("fax"));
        assert_eq!(c.text_of("NOTE").unwrap(), "café au lait");
    }

    #[test]
    fn nested_components_and_errors() {
        let cal = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:x\nBEGIN:VALARM\nEND:VALARM\nEND:VEVENT\nEND:VCALENDAR\n";
        let c = parse(cal).unwrap();
        assert_eq!(c.children[0].children[0].name, "VALARM");
        assert_eq!(parse("BEGIN:VCARD\n"), Err(VObjectError::Unbalanced));
        assert_eq!(parse("END:VCARD\n"), Err(VObjectError::Unbalanced));
        assert_eq!(parse("BEGIN:A\nEND:B\n"), Err(VObjectError::Unbalanced));
        // Found by fuzzing: a name the writer cannot give back.
        assert_eq!(
            parse("BEGIN:VCARD\nBEGIN:\t\0\0.\nEND:\t\0\0.\nEND:VCARD\n"),
            Err(VObjectError::InvalidName)
        );
        assert_eq!(parse("BEGIN:\nEND:\n"), Err(VObjectError::InvalidName));
        // Found by fuzzing: a quoted-printable value ending in a soft break
        // must not swallow END when written and read again.
        let mut c = Component::new("VCARD");
        c.props
            .push(Property::raw("NOTE", "a=").with_param("ENCODING", &["QUOTED-PRINTABLE"]));
        let back = parse(&c.to_text()).unwrap();
        assert_eq!(back.text_of("NOTE").as_deref(), Some("a"));
        let long = format!(
            "BEGIN:VCARD\nNOTE;ENCODING=QUOTED-PRINTABLE:{}=\n b\nEND:VCARD\n",
            "x".repeat(70)
        );
        assert_eq!(parse(&long).unwrap().props.len(), 1);
        assert_eq!(parse("hello"), Err(VObjectError::Empty));
        let deep = "BEGIN:A\n".repeat(9) + &"END:A\n".repeat(9);
        assert_eq!(parse(&deep), Err(VObjectError::TooDeep));
        assert_eq!(
            parse_all("BEGIN:A\nEND:A\nBEGIN:B\nEND:B\n").unwrap().len(),
            2
        );
    }

    #[test]
    fn writes_folded_round_trip() {
        let mut c = Component::new("VCARD");
        c.props.push(Property::text("NOTE", &"é".repeat(60)));
        c.props
            .push(Property::raw("TEL", "+352").with_param("TYPE", &["WORK", "VOICE"]));
        c.props
            .push(Property::raw("X-Y", "1").with_param("LABEL", &["a;b"]));
        let text = c.to_text();
        assert!(text.lines().all(|l| l.len() <= 76), "{text}");
        assert!(text.contains("TEL;TYPE=WORK,VOICE:+352\r\n"));
        assert!(text.contains("X-Y;LABEL=\"a;b\":1\r\n"));
        assert_eq!(parse(&text).unwrap(), c);
    }

    #[test]
    fn escaping_round_trips() {
        let s = "a\\b;c,d\ne";
        assert_eq!(escape(s), "a\\\\b\\;c\\,d\\ne");
        assert_eq!(unescape(&escape(s)), s);
    }

    #[test]
    fn binary_values() {
        let c = parse("BEGIN:VCARD\nPHOTO;ENCODING=b;TYPE=JPEG:aGk=\nEND:VCARD").unwrap();
        assert_eq!(c.prop("PHOTO").unwrap().binary().unwrap(), b"hi");
        let c = parse("BEGIN:VCARD\nPHOTO:data:image/png;base64,aGk=\nEND:VCARD").unwrap();
        assert_eq!(c.prop("PHOTO").unwrap().binary().unwrap(), b"hi");
        let c = parse("BEGIN:VCARD\nPHOTO:http://x/y.png\nEND:VCARD").unwrap();
        assert!(c.prop("PHOTO").unwrap().binary().is_none());
    }
}
