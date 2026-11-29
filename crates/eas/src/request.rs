//! Request parameters from the ActiveSync query string (MS-ASHTTP 2.2.1.1.1).
//!
//! Clients send either a plain query string
//! (`?Cmd=Sync&User=a@b.c&DeviceId=ABC123&DeviceType=iPhone`) or, since 12.1,
//! a single base64-encoded binary blob. Both forms decode to [`RequestParams`].
//!
//! Ported from Z-Push 2.7.7 `lib/request/request.php` (`Initialize`,
//! `decodeBase64URI`), with stricter validation: invalid values are rejected
//! instead of silently filtered.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::{Command, ProtocolVersion};

/// Maximum length of a query string we are willing to parse.
const MAX_QUERY_LEN: usize = 4096;
/// MS-ASHTTP: device ids are at most 32 characters.
const MAX_DEVICE_ID_LEN: usize = 32;
/// MS-ASHTTP: device types are at most 16 characters; allow some slack.
const MAX_DEVICE_TYPE_LEN: usize = 64;

/// Base64 command-parameter tags (MS-ASHTTP 2.2.1.1.1.1.3).
mod tag {
    pub const ATTACHMENT_NAME: u8 = 0;
    pub const COLLECTION_ID: u8 = 1;
    pub const ITEM_ID: u8 = 3;
    pub const LONG_ID: u8 = 4;
    pub const OCCURRENCE: u8 = 6;
    pub const OPTIONS: u8 = 7;
    pub const USER: u8 = 8;
}

/// Bits of the base64 `Options` parameter.
const OPTION_SAVE_IN_SENT: u8 = 0x01;
const OPTION_ACCEPT_MULTIPART: u8 = 0x02;

/// Parameters of one ActiveSync request, from either query-string form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestParams {
    /// The command, if present and known.
    pub command: Option<Command>,
    /// The `User` parameter, lower-cased. Not authenticated.
    pub user: Option<String>,
    /// Device id, lower-cased (hex-encoded for base64 requests).
    pub device_id: Option<String>,
    /// Device type, e.g. `iPhone` or `Outlook`.
    pub device_type: Option<String>,
    /// Protocol version. Only set by base64 requests; plain requests carry
    /// it in the `MS-ASProtocolVersion` header.
    pub protocol_version: Option<ProtocolVersion>,
    /// Policy key. Only set by base64 requests; plain requests carry it in
    /// the `X-MS-PolicyKey` header.
    pub policy_key: Option<u32>,
    /// Locale id (base64 requests only).
    pub locale: Option<u16>,
    /// `AttachmentName` parameter.
    pub attachment_name: Option<String>,
    /// `CollectionId` parameter.
    pub collection_id: Option<String>,
    /// `ItemId` parameter.
    pub item_id: Option<String>,
    /// `LongId` parameter.
    pub long_id: Option<String>,
    /// `Occurrence` parameter.
    pub occurrence: Option<String>,
    /// Save a sent message in the Sent folder.
    pub save_in_sent: bool,
    /// Client accepts multipart responses (base64 `Options` bit).
    pub accept_multipart: bool,
}

/// Why a query string could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryError {
    /// The query string is longer than we accept.
    TooLong,
    /// The query string is neither a plain query nor valid base64.
    NotBase64,
    /// The base64 blob ended early.
    Truncated,
    /// `Cmd` names an unknown command.
    UnknownCommand(String),
    /// The base64 command code is unknown.
    UnknownCommandCode(u8),
    /// The base64 protocol version is not supported.
    UnsupportedVersion(u8),
    /// A parameter value has invalid characters or length.
    InvalidValue(&'static str),
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => f.write_str("query string too long"),
            Self::NotBase64 => f.write_str("query string is not a valid ActiveSync query"),
            Self::Truncated => f.write_str("base64 query string is truncated"),
            Self::UnknownCommand(c) => write!(f, "unknown command {c:?}"),
            Self::UnknownCommandCode(c) => write!(f, "unknown command code {c}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported protocol version byte {v}"),
            Self::InvalidValue(name) => write!(f, "invalid value for {name}"),
        }
    }
}

impl std::error::Error for QueryError {}

impl RequestParams {
    /// Parses a raw (still percent-encoded) query string.
    ///
    /// # Errors
    ///
    /// Returns a [`QueryError`] when the query string is malformed or holds
    /// invalid values.
    pub fn parse(query: &str) -> Result<Self, QueryError> {
        if query.len() > MAX_QUERY_LEN {
            return Err(QueryError::TooLong);
        }
        if query.contains('=')
            && query
                .split('&')
                .any(|p| p.contains('=') && !p.ends_with('='))
        {
            // Base64 may end with '=' padding but never contains "key=value".
            if let Some(params) = Self::parse_plain(query)? {
                return Ok(params);
            }
        }
        Self::parse_base64(query)
    }

    /// Parses `Cmd=…&User=…` form. Returns `None` if no known key was seen.
    fn parse_plain(query: &str) -> Result<Option<Self>, QueryError> {
        let mut p = Self::default();
        let mut seen = false;
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            seen = true;
            match key.as_ref() {
                "Cmd" => {
                    p.command = Some(
                        value
                            .parse()
                            .map_err(|_| QueryError::UnknownCommand(value.clone().into_owned()))?,
                    );
                }
                "User" => p.user = Some(value.to_lowercase()),
                "DeviceId" => p.device_id = Some(device_id(&value)?),
                "DeviceType" => p.device_type = Some(device_type(&value)?),
                "AttachmentName" => p.attachment_name = Some(value.into_owned()),
                "CollectionId" => p.collection_id = Some(value.into_owned()),
                "ItemId" => p.item_id = Some(value.into_owned()),
                "LongId" => p.long_id = Some(value.into_owned()),
                "Occurrence" => p.occurrence = Some(value.into_owned()),
                "SaveInSent" => p.save_in_sent = value == "T",
                _ => {}
            }
        }
        Ok(seen.then_some(p))
    }

    /// Parses the base64 binary form (MS-ASHTTP 2.2.1.1.1.1).
    fn parse_base64(query: &str) -> Result<Self, QueryError> {
        let unescaped: String = percent_decode(query).ok_or(QueryError::NotBase64)?;
        let raw = STANDARD
            .decode(unescaped.trim())
            .map_err(|_| QueryError::NotBase64)?;
        let mut r = Bytes { data: &raw, pos: 0 };

        let version_byte = r.u8()?;
        let protocol_version = ProtocolVersion::from_base64_byte(version_byte)
            .ok_or(QueryError::UnsupportedVersion(version_byte))?;
        let code = r.u8()?;
        let command = Command::from_code(code).ok_or(QueryError::UnknownCommandCode(code))?;
        let locale = u16::from_le_bytes([r.u8()?, r.u8()?]);

        let dev_id_len = usize::from(r.u8()?);
        if dev_id_len == 0 || dev_id_len > MAX_DEVICE_ID_LEN {
            return Err(QueryError::InvalidValue("DeviceId"));
        }
        let device_id = hex(r.take(dev_id_len)?);

        let policy_key = match r.u8()? {
            0 => None,
            4 => {
                let b = r.take(4)?;
                Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            }
            _ => return Err(QueryError::InvalidValue("PolicyKey")),
        };

        let dev_type_len = usize::from(r.u8()?);
        let dev_type = std::str::from_utf8(r.take(dev_type_len)?)
            .map_err(|_| QueryError::InvalidValue("DeviceType"))?;

        let mut p = Self {
            command: Some(command),
            device_id: Some(device_id),
            device_type: Some(device_type(dev_type)?),
            protocol_version: Some(protocol_version),
            policy_key,
            locale: Some(locale),
            ..Self::default()
        };

        while !r.is_empty() {
            let tag = r.u8()?;
            let len = usize::from(r.u8()?);
            let value = r.take(len)?;
            let text = || {
                std::str::from_utf8(value)
                    .map(str::to_owned)
                    .map_err(|_| QueryError::InvalidValue("command parameter"))
            };
            match tag {
                tag::ATTACHMENT_NAME => p.attachment_name = Some(text()?),
                tag::COLLECTION_ID => p.collection_id = Some(text()?),
                tag::ITEM_ID => p.item_id = Some(text()?),
                tag::LONG_ID => p.long_id = Some(text()?),
                tag::OCCURRENCE => p.occurrence = Some(text()?),
                tag::USER => p.user = Some(text()?.to_lowercase()),
                tag::OPTIONS => {
                    let bits = value.first().copied().unwrap_or(0);
                    p.save_in_sent = bits & OPTION_SAVE_IN_SENT != 0;
                    p.accept_multipart = bits & OPTION_ACCEPT_MULTIPART != 0;
                }
                _ => {} // Deprecated or unknown parameters are ignored.
            }
        }
        Ok(p)
    }
}

fn device_id(v: &str) -> Result<String, QueryError> {
    if v.is_empty() || v.len() > MAX_DEVICE_ID_LEN || !v.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(QueryError::InvalidValue("DeviceId"));
    }
    Ok(v.to_ascii_lowercase())
}

fn device_type(v: &str) -> Result<String, QueryError> {
    if v.is_empty()
        || v.len() > MAX_DEVICE_TYPE_LEN
        || !v
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(QueryError::InvalidValue("DeviceType"));
    }
    Ok(v.to_owned())
}

fn hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Decodes `%XX` escapes. Base64 query strings are often sent with
/// `+`, `/` and `=` percent-encoded.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let h = bytes.get(i + 1..i + 3)?;
            let v = u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()?;
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

struct Bytes<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bytes<'a> {
    fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn u8(&mut self) -> Result<u8, QueryError> {
        let b = *self.data.get(self.pos).ok_or(QueryError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], QueryError> {
        let end = self.pos.checked_add(n).ok_or(QueryError::Truncated)?;
        let s = self.data.get(self.pos..end).ok_or(QueryError::Truncated)?;
        self.pos = end;
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::{QueryError, RequestParams};
    use crate::{Command, ProtocolVersion};

    #[test]
    fn parses_plain_query() {
        let p = RequestParams::parse(
            "Cmd=FolderSync&User=Nuno%40example.org&DeviceId=ABC123def&DeviceType=iPhone",
        )
        .unwrap();
        assert_eq!(p.command, Some(Command::FolderSync));
        assert_eq!(p.user.as_deref(), Some("nuno@example.org"));
        assert_eq!(p.device_id.as_deref(), Some("abc123def"));
        assert_eq!(p.device_type.as_deref(), Some("iPhone"));
        assert_eq!(p.protocol_version, None);
    }

    #[test]
    fn plain_query_rejects_bad_values() {
        assert_eq!(
            RequestParams::parse("Cmd=GetHierarchy&DeviceId=a&DeviceType=b"),
            Err(QueryError::UnknownCommand("GetHierarchy".into()))
        );
        assert_eq!(
            RequestParams::parse("Cmd=Sync&DeviceId=../etc&DeviceType=b"),
            Err(QueryError::InvalidValue("DeviceId"))
        );
    }

    fn base64_query() -> Vec<u8> {
        let mut b = vec![
            161, // 16.1
            18,  // Ping
            0x09, 0x04, // locale 0x0409 (en-US), little endian
            4, 0xDE, 0xAD, 0xBE, 0xEF, // device id
            4, 0x78, 0x56, 0x34, 0x12, // policy key 0x12345678
            6,    // device type length
        ];
        b.extend_from_slice(b"iPhone");
        b.extend_from_slice(&[8, 3]);
        b.extend_from_slice(b"Bob");
        b.extend_from_slice(&[7, 1, 0x03]);
        b
    }

    #[test]
    fn parses_base64_query() {
        let q = STANDARD.encode(base64_query());
        let p = RequestParams::parse(&q).unwrap();
        assert_eq!(p.protocol_version, Some(ProtocolVersion::V16_1));
        assert_eq!(p.command, Some(Command::Ping));
        assert_eq!(p.locale, Some(0x0409));
        assert_eq!(p.device_id.as_deref(), Some("deadbeef"));
        assert_eq!(p.policy_key, Some(0x1234_5678));
        assert_eq!(p.device_type.as_deref(), Some("iPhone"));
        assert_eq!(p.user.as_deref(), Some("bob"));
        assert!(p.save_in_sent && p.accept_multipart);
    }

    #[test]
    fn parses_percent_encoded_base64() {
        let q = STANDARD
            .encode(base64_query())
            .replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D");
        assert_eq!(
            RequestParams::parse(&q).unwrap().command,
            Some(Command::Ping)
        );
    }

    #[test]
    fn rejects_truncated_and_unsupported_base64() {
        let mut b = base64_query();
        b.truncate(10);
        assert_eq!(
            RequestParams::parse(&STANDARD.encode(&b)),
            Err(QueryError::Truncated)
        );
        let mut old = base64_query();
        old[0] = 121;
        assert_eq!(
            RequestParams::parse(&STANDARD.encode(&old)),
            Err(QueryError::UnsupportedVersion(121))
        );
        assert_eq!(
            RequestParams::parse("not base64!"),
            Err(QueryError::NotBase64)
        );
    }
}
