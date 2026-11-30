//! Autodiscover: tells a device which URL to sync with, given only the
//! user's mail address.
//!
//! Two forms are served:
//!
//! - The POX (plain old XML) request with the `mobilesync` response schema,
//!   which iOS Mail and other ActiveSync clients POST to
//!   `/autodiscover/autodiscover.xml` with Basic authentication. Ported from
//!   Z-Push 2.7.7 `src/autodiscover/autodiscover.php` and `response.xml`.
//! - Autodiscover v2 (`/autodiscover/autodiscover.json/v1.0/<address>?Protocol=ActiveSync`),
//!   a GET without authentication that Outlook uses. Z-Push 2.7.7 has no
//!   counterpart; the response is the documented `{"Protocol", "Url"}` pair.
//!
//! The request parser keeps only the two elements it needs, limits size
//! and depth, and never resolves entities beyond XML's predefined ones.

use quick_xml::NsReader;
use quick_xml::events::Event;

/// Largest request body read, as Z-Push 2.7.7 `MAXINPUTSIZE`.
pub const MAX_REQUEST: usize = 8192;
/// Deepest element nesting accepted.
const MAX_DEPTH: usize = 16;
/// Longest mail address accepted.
const MAX_ADDRESS: usize = 320;

/// The only response schema served.
pub const MOBILESYNC_SCHEMA: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006";

/// Why a request cannot be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutodiscoverError {
    /// Larger than [`MAX_REQUEST`].
    TooLarge,
    /// Not well-formed XML, too deep, or missing `Request/EMailAddress` or
    /// `Request/AcceptableResponseSchema`.
    Invalid(String),
    /// A response schema other than `mobilesync` (Outlook for Windows asks
    /// for the `outlook` one).
    UnsupportedSchema(String),
}

impl std::fmt::Display for AutodiscoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(f, "autodiscover request too large"),
            Self::Invalid(m) => write!(f, "invalid autodiscover request: {m}"),
            Self::UnsupportedSchema(s) => {
                write!(f, "unsupported autodiscover response schema {s:?}")
            }
        }
    }
}

impl std::error::Error for AutodiscoverError {}

/// A parsed POX request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// `Request/EMailAddress`.
    pub email: String,
}

/// Parses a POX autodiscover request and checks that it asks for the
/// `mobilesync` schema.
///
/// # Errors
///
/// Returns an [`AutodiscoverError`] for oversized, malformed or
/// unsupported requests.
pub fn parse_request(body: &[u8]) -> Result<Request, AutodiscoverError> {
    if body.len() > MAX_REQUEST {
        return Err(AutodiscoverError::TooLarge);
    }
    let invalid = |m: &str| AutodiscoverError::Invalid(m.to_owned());
    let mut reader = NsReader::from_reader(body);
    let mut path: Vec<String> = Vec::new();
    let mut email: Option<String> = None;
    let mut schema: Option<String> = None;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if path.len() >= MAX_DEPTH {
                    return Err(invalid("nested too deeply"));
                }
                let name = e.local_name().as_ref().to_owned();
                path.push(name);
            }
            Ok(Event::End(_)) => {
                path.pop();
            }
            Ok(Event::Text(t)) => {
                let text = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                append_field(&path, &text, &mut email, &mut schema)?;
            }
            Ok(Event::GeneralRef(r)) => {
                let name = r.xml_content(quick_xml::XmlVersion::Implicit1_0);
                let text = match r.resolve_char_ref() {
                    Ok(Some(c)) => c.to_string(),
                    Ok(None) => predefined_entity(&name)
                        .ok_or_else(|| invalid("unknown entity"))?
                        .to_owned(),
                    Err(e) => return Err(AutodiscoverError::Invalid(e.to_string())),
                };
                append_field(&path, &text, &mut email, &mut schema)?;
            }
            Ok(Event::CData(t)) => {
                let text = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                append_field(&path, &text, &mut email, &mut schema)?;
            }
            Ok(Event::Eof) => break,
            Ok(Event::DocType(_)) => return Err(invalid("DTDs are not accepted")),
            Ok(_) => {}
            Err(e) => return Err(AutodiscoverError::Invalid(e.to_string())),
        }
        buf.clear();
    }
    let email = email
        .map(|e| e.trim().to_owned())
        .filter(|e| !e.is_empty())
        .ok_or_else(|| invalid("no email address"))?;
    if !email.contains('@') || email.chars().any(char::is_control) {
        return Err(invalid("malformed email address"));
    }
    let schema = schema
        .map(|s| s.trim().to_owned())
        .ok_or_else(|| invalid("no AcceptableResponseSchema"))?;
    if !schema.eq_ignore_ascii_case(MOBILESYNC_SCHEMA) {
        return Err(AutodiscoverError::UnsupportedSchema(schema));
    }
    Ok(Request { email })
}

/// Adds text to the field the current element path names.
fn append_field(
    path: &[String],
    text: &str,
    email: &mut Option<String>,
    schema: &mut Option<String>,
) -> Result<(), AutodiscoverError> {
    let target = match path {
        [root, req, field] if root == "Autodiscover" && req == "Request" => match field.as_str() {
            "EMailAddress" => email,
            "AcceptableResponseSchema" => schema,
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    let s = target.get_or_insert_with(String::new);
    s.push_str(text);
    if s.len() > MAX_ADDRESS.max(MOBILESYNC_SCHEMA.len()) {
        return Err(AutodiscoverError::Invalid("field too long".to_owned()));
    }
    Ok(())
}

fn predefined_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        _ => return None,
    })
}

/// The `mobilesync` response naming `url` as the server for `email`, as
/// Z-Push 2.7.7 `response.xml` (the display name is the address, since
/// the IMAP backend knows no full names).
#[must_use]
pub fn mobilesync_response(email: &str, url: &str) -> String {
    let email = escape(email);
    let url = escape(url);
    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
            "<Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006\">",
            "<Response xmlns=\"{schema}\">",
            "<Culture>en:us</Culture>",
            "<User><DisplayName>{email}</DisplayName><EMailAddress>{email}</EMailAddress></User>",
            "<Action><Settings><Server>",
            "<Type>MobileSync</Type><Url>{url}</Url><Name>{url}</Name>",
            "</Server></Settings></Action>",
            "</Response></Autodiscover>\n"
        ),
        schema = MOBILESYNC_SCHEMA,
        email = email,
        url = url,
    )
}

/// The Autodiscover v2 answer for `protocol`, or `None` if it is not
/// ActiveSync.
#[must_use]
pub fn v2_response(protocol: &str, url: &str) -> Option<String> {
    if !protocol.eq_ignore_ascii_case("activesync") {
        return None;
    }
    Some(
        serde_json::json!({
            "Protocol": "ActiveSync",
            "Url": url,
        })
        .to_string(),
    )
}

/// The Autodiscover v2 error body for an unsupported protocol.
#[must_use]
pub fn v2_unsupported(protocol: &str) -> String {
    serde_json::json!({
        "ErrorCode": "ProtocolNotSupported",
        "ErrorMessage": format!("The given protocol value '{protocol}' is invalid. Supported values are 'ActiveSync'."),
    })
    .to_string()
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// The request iOS Mail sends.
    const IOS_REQUEST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006">
  <Request>
    <EMailAddress>nuno@example.org</EMailAddress>
    <AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema>
  </Request>
</Autodiscover>"#;

    #[test]
    fn parses_ios_request() {
        let r = parse_request(IOS_REQUEST.as_bytes()).unwrap();
        assert_eq!(r.email, "nuno@example.org");
    }

    #[test]
    fn rejects_outlook_schema() {
        let body = IOS_REQUEST.replace("mobilesync/responseschema", "outlook/responseschema");
        assert!(matches!(
            parse_request(body.as_bytes()),
            Err(AutodiscoverError::UnsupportedSchema(_))
        ));
    }

    #[test]
    fn rejects_missing_fields_and_dtds() {
        let no_mail = IOS_REQUEST.replace("<EMailAddress>nuno@example.org</EMailAddress>", "");
        assert!(matches!(
            parse_request(no_mail.as_bytes()),
            Err(AutodiscoverError::Invalid(_))
        ));
        let dtd = IOS_REQUEST.replace(
            "<Autodiscover xmlns",
            "<!DOCTYPE x [<!ENTITY e \"a\">]><Autodiscover xmlns",
        );
        assert!(parse_request(dtd.as_bytes()).is_err());
        assert!(parse_request(b"not xml <<<").is_err());
        assert_eq!(
            parse_request(&vec![b' '; MAX_REQUEST + 1]),
            Err(AutodiscoverError::TooLarge)
        );
    }

    #[test]
    fn ignores_fields_outside_request() {
        let body = IOS_REQUEST.replace(
            "<Request>",
            "<Other><EMailAddress>evil@example.net</EMailAddress></Other><Request>",
        );
        assert_eq!(
            parse_request(body.as_bytes()).unwrap().email,
            "nuno@example.org"
        );
    }

    #[test]
    fn decodes_entities() {
        let body = IOS_REQUEST.replace("nuno@example.org", "o&apos;neil@example.org");
        assert_eq!(
            parse_request(body.as_bytes()).unwrap().email,
            "o'neil@example.org"
        );
    }

    #[test]
    fn response_names_the_server() {
        let xml = mobilesync_response(
            "a<b@example.org",
            "https://mail.example.org/Microsoft-Server-ActiveSync",
        );
        assert!(xml.contains("<Type>MobileSync</Type>"));
        assert!(xml.contains("<Url>https://mail.example.org/Microsoft-Server-ActiveSync</Url>"));
        assert!(xml.contains("<EMailAddress>a&lt;b@example.org</EMailAddress>"));
        assert!(xml.contains(MOBILESYNC_SCHEMA));
    }

    #[test]
    fn v2_answers_activesync_only() {
        let url = "https://mail.example.org/Microsoft-Server-ActiveSync";
        let v: serde_json::Value =
            serde_json::from_str(&v2_response("activesync", url).unwrap()).unwrap();
        assert_eq!(v["Protocol"], "ActiveSync");
        assert_eq!(v["Url"], url);
        assert!(v2_response("Ews", url).is_none());
        assert!(v2_unsupported("Ews").contains("ProtocolNotSupported"));
    }
}
