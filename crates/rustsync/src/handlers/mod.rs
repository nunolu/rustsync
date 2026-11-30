//! ActiveSync command handlers.

pub mod find;
pub mod foldersync;
pub mod getitemestimate;
pub mod itemoperations;
pub mod meetingresponse;
pub mod moveitems;
pub mod ping;
pub mod provision;
pub mod search;
pub mod sendmail;
pub mod settings;
pub mod sync;

use std::fmt;

use rustsync_eas::{Command, ProtocolVersion};
use rustsync_wbxml::Element;

use crate::dav::{DavStore, Login};
use crate::imap::MailStore;
use crate::push::Push;
use crate::smtp::Submission;
use crate::state::{DeviceKey, StateError, StateStore};

/// The user's verified login, passed on to the IMAP backend.
#[derive(Clone)]
pub struct Credentials {
    /// Login name as the user typed it (Dovecot may be case-sensitive).
    pub user: String,
    /// Password.
    pub password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// Backends available to handlers.
#[derive(Clone, Copy)]
pub struct Backends<'a> {
    /// Device and sync state.
    pub state: &'a StateStore,
    /// Mail access.
    pub mail: &'a dyn MailStore,
    /// Mail submission.
    pub smtp: &'a dyn Submission,
    /// Waiting devices (Ping, long-poll Sync).
    pub push: &'a Push,
    /// Contacts and calendars, if a DAV server is configured.
    pub dav: Option<&'a dyn DavStore>,
    /// Address books held for GAL searches.
    pub gal: &'a crate::gal::Cache,
    /// The user's Sieve scripts (out of office), if `[sieve]` is set.
    pub sieve: Option<&'a dyn crate::sieve::ScriptStore>,
}

impl Context {
    /// The login for the DAV server.
    #[must_use]
    pub fn dav_login(&self) -> Login<'_> {
        Login {
            user: &self.credentials.user,
            password: &self.credentials.password,
        }
    }
}

/// Everything a handler needs to know about the request.
#[derive(Debug, Clone)]
pub struct Context {
    /// Authenticated user and device.
    pub device: DeviceKey,
    /// The verified login.
    pub credentials: Credentials,
    /// Device type, e.g. `iPhone`.
    pub device_type: String,
    /// Negotiated protocol version.
    pub version: ProtocolVersion,
    /// The command being handled.
    pub command: Command,
}

/// What a handler sends back.
#[derive(Debug)]
pub enum Reply {
    /// A WBXML document (HTTP 200).
    Wbxml(Element),
    /// A WBXML document plus the `MS-ASProtocolVersions` and
    /// `MS-ASProtocolCommands` headers (FolderSync with SyncKey 0).
    WbxmlWithProtocolHeaders(Element),
    /// An empty body (HTTP 200): SendMail and friends on success.
    Empty,
    /// The command is not implemented yet (HTTP 501).
    NotImplemented,
}

/// A handler failure that maps to an HTTP error.
#[derive(Debug)]
pub enum HandlerError {
    /// The request body is missing or malformed (HTTP 400).
    BadRequest(&'static str),
    /// State storage failed (HTTP 500).
    State(StateError),
}

impl From<StateError> for HandlerError {
    fn from(e: StateError) -> Self {
        Self::State(e)
    }
}

impl std::fmt::Display for HandlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(m) => write!(f, "bad request: {m}"),
            Self::State(e) => e.fmt(f),
        }
    }
}

/// Routes a command to its handler.
///
/// # Errors
///
/// Returns [`HandlerError`] for malformed requests or storage failures.
pub async fn dispatch(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    match ctx.command {
        Command::Provision => provision::handle(ctx, backends.state, body)
            .await
            .map(Reply::Wbxml),
        Command::FolderSync => foldersync::handle(ctx, backends, body).await,
        Command::Sync => sync::handle(ctx, backends, body).await,
        Command::SendMail | Command::SmartReply | Command::SmartForward => {
            sendmail::handle(ctx, backends, body).await
        }
        Command::ItemOperations => itemoperations::handle(ctx, backends, body).await,
        Command::MoveItems => moveitems::handle(ctx, backends, body).await,
        Command::GetItemEstimate => getitemestimate::handle(ctx, backends, body).await,
        Command::Ping => ping::handle(ctx, backends, body).await,
        Command::MeetingResponse => meetingresponse::handle(ctx, backends, body).await,
        Command::Search => search::handle(ctx, backends, body).await,
        Command::Settings => settings::handle(ctx, backends, body).await,
        Command::Find => find::handle(ctx, backends, body).await,
        _ => Ok(Reply::NotImplemented),
    }
}

/// A context for handler tests.
#[cfg(test)]
#[must_use]
pub fn test_context(command: Command) -> Context {
    Context {
        device: DeviceKey {
            user: "nuno@example.org".into(),
            device_id: "abc123".into(),
        },
        credentials: Credentials {
            user: "nuno@example.org".into(),
            password: "pw".into(),
        },
        device_type: "iPhone".into(),
        version: ProtocolVersion::V16_1,
        command,
    }
}
