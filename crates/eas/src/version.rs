use std::fmt;
use std::str::FromStr;

/// An ActiveSync protocol version supported by rustsync.
///
/// Versions below 14.0 are deliberately not supported: every current client
/// (iOS Mail, Android, Outlook) speaks 14.1 or 16.x.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProtocolVersion {
    /// 14.0
    V14_0,
    /// 14.1
    V14_1,
    /// 16.0
    V16_0,
    /// 16.1
    V16_1,
}

impl ProtocolVersion {
    /// All supported versions, oldest first.
    pub const ALL: [Self; 4] = [Self::V14_0, Self::V14_1, Self::V16_0, Self::V16_1];

    /// The newest supported version.
    pub const LATEST: Self = Self::V16_1;

    /// The version string as sent in `MS-ASProtocolVersion`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V14_0 => "14.0",
            Self::V14_1 => "14.1",
            Self::V16_0 => "16.0",
            Self::V16_1 => "16.1",
        }
    }

    /// Value of the `MS-ASProtocolVersions` header sent in OPTIONS responses.
    #[must_use]
    pub fn header_value() -> String {
        Self::ALL.map(Self::as_str).join(",")
    }

    /// Decodes the one-byte version from a base64-encoded query string
    /// (the version times ten, e.g. `141` for 14.1).
    #[must_use]
    pub const fn from_base64_byte(b: u8) -> Option<Self> {
        match b {
            140 => Some(Self::V14_0),
            141 => Some(Self::V14_1),
            160 => Some(Self::V16_0),
            161 => Some(Self::V16_1),
            _ => None,
        }
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error for an ActiveSync version rustsync does not support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedVersion(pub String);

impl fmt::Display for UnsupportedVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unsupported ActiveSync version {:?}", self.0)
    }
}

impl std::error::Error for UnsupportedVersion {}

impl FromStr for ProtocolVersion {
    type Err = UnsupportedVersion;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == s.trim())
            .ok_or_else(|| UnsupportedVersion(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::ProtocolVersion;

    #[test]
    fn parses_and_orders_versions() {
        assert_eq!("14.1".parse(), Ok(ProtocolVersion::V14_1));
        assert!("12.1".parse::<ProtocolVersion>().is_err());
        assert!(ProtocolVersion::V14_0 < ProtocolVersion::V16_1);
        assert_eq!(ProtocolVersion::header_value(), "14.0,14.1,16.0,16.1");
        assert_eq!(
            ProtocolVersion::from_base64_byte(161),
            Some(ProtocolVersion::V16_1)
        );
        assert_eq!(ProtocolVersion::from_base64_byte(121), None);
    }
}
