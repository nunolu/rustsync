use std::fmt;
use std::str::FromStr;

/// An ActiveSync command (MS-ASCMD).
///
/// Deprecated commands (GetHierarchy, CreateCollection, DeleteCollection,
/// MoveCollection, Notify) are not represented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Command {
    /// Sync
    Sync,
    /// SendMail
    SendMail,
    /// SmartForward
    SmartForward,
    /// SmartReply
    SmartReply,
    /// GetAttachment
    GetAttachment,
    /// FolderSync
    FolderSync,
    /// FolderCreate
    FolderCreate,
    /// FolderDelete
    FolderDelete,
    /// FolderUpdate
    FolderUpdate,
    /// MoveItems
    MoveItems,
    /// GetItemEstimate
    GetItemEstimate,
    /// MeetingResponse
    MeetingResponse,
    /// Search
    Search,
    /// Settings
    Settings,
    /// Ping
    Ping,
    /// ItemOperations
    ItemOperations,
    /// Provision
    Provision,
    /// ResolveRecipients
    ResolveRecipients,
    /// ValidateCert
    ValidateCert,
    /// Find (16.1)
    Find,
}

impl Command {
    /// All commands, in base64 command-code order.
    pub const ALL: [Self; 20] = [
        Self::Sync,
        Self::SendMail,
        Self::SmartForward,
        Self::SmartReply,
        Self::GetAttachment,
        Self::FolderSync,
        Self::FolderCreate,
        Self::FolderDelete,
        Self::FolderUpdate,
        Self::MoveItems,
        Self::GetItemEstimate,
        Self::MeetingResponse,
        Self::Search,
        Self::Settings,
        Self::Ping,
        Self::ItemOperations,
        Self::Provision,
        Self::ResolveRecipients,
        Self::ValidateCert,
        Self::Find,
    ];

    /// The command name as used in `Cmd=` and `MS-ASProtocolCommands`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sync => "Sync",
            Self::SendMail => "SendMail",
            Self::SmartForward => "SmartForward",
            Self::SmartReply => "SmartReply",
            Self::GetAttachment => "GetAttachment",
            Self::FolderSync => "FolderSync",
            Self::FolderCreate => "FolderCreate",
            Self::FolderDelete => "FolderDelete",
            Self::FolderUpdate => "FolderUpdate",
            Self::MoveItems => "MoveItems",
            Self::GetItemEstimate => "GetItemEstimate",
            Self::MeetingResponse => "MeetingResponse",
            Self::Search => "Search",
            Self::Settings => "Settings",
            Self::Ping => "Ping",
            Self::ItemOperations => "ItemOperations",
            Self::Provision => "Provision",
            Self::ResolveRecipients => "ResolveRecipients",
            Self::ValidateCert => "ValidateCert",
            Self::Find => "Find",
        }
    }

    /// The command code used in base64-encoded query strings (MS-ASHTTP 2.2.1.1.1.1.2).
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Sync => 0,
            Self::SendMail => 1,
            Self::SmartForward => 2,
            Self::SmartReply => 3,
            Self::GetAttachment => 4,
            Self::FolderSync => 9,
            Self::FolderCreate => 10,
            Self::FolderDelete => 11,
            Self::FolderUpdate => 12,
            Self::MoveItems => 13,
            Self::GetItemEstimate => 14,
            Self::MeetingResponse => 15,
            Self::Search => 16,
            Self::Settings => 17,
            Self::Ping => 18,
            Self::ItemOperations => 19,
            Self::Provision => 20,
            Self::ResolveRecipients => 21,
            Self::ValidateCert => 22,
            Self::Find => 23,
        }
    }

    /// Looks up a command by its base64 command code.
    #[must_use]
    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.code() == code)
    }

    /// Whether the command may be sent before the device has completed
    /// provisioning. Ported from Z-Push 2.7.7 `lib/core/zpush.php`
    /// (`UNPROVISIONED` flag).
    #[must_use]
    pub const fn allowed_unprovisioned(self) -> bool {
        matches!(self, Self::Provision | Self::Ping)
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error for an unknown or unsupported command name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownCommand(pub String);

impl fmt::Display for UnknownCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown ActiveSync command {:?}", self.0)
    }
}

impl std::error::Error for UnknownCommand {}

impl FromStr for Command {
    type Err = UnknownCommand;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|c| c.as_str().eq_ignore_ascii_case(s))
            .ok_or_else(|| UnknownCommand(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::Command;

    #[test]
    fn codes_round_trip() {
        for c in Command::ALL {
            assert_eq!(Command::from_code(c.code()), Some(c));
            assert_eq!(c.as_str().parse(), Ok(c));
        }
        assert_eq!(Command::from_code(5), None, "GetHierarchy is deprecated");
    }
}
