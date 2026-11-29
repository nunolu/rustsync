//! ActiveSync command handlers.

pub mod provision;

use rustsync_eas::{Command, ProtocolVersion};
use rustsync_wbxml::Element;

use crate::state::{DeviceKey, StateError, StateStore};

/// Everything a handler needs to know about the request.
#[derive(Debug, Clone)]
pub struct Context {
    /// Authenticated user and device.
    pub device: DeviceKey,
    /// Device type, e.g. `iPhone`.
    #[expect(dead_code, reason = "used by the FolderSync and Sync handlers")]
    pub device_type: String,
    /// Negotiated protocol version.
    #[expect(dead_code, reason = "used by the FolderSync and Sync handlers")]
    pub version: ProtocolVersion,
    /// The command being handled.
    pub command: Command,
}

/// What a handler sends back.
#[derive(Debug)]
pub enum Reply {
    /// A WBXML document (HTTP 200).
    Wbxml(Element),
    /// The command is not implemented yet (HTTP 501).
    NotImplemented,
}

/// A handler failure that maps to an HTTP error.
#[derive(Debug)]
pub enum HandlerError {
    /// The request body is missing or malformed (HTTP 400).
    #[expect(dead_code, reason = "used by the FolderSync and Sync handlers")]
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
    state: &StateStore,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    match ctx.command {
        Command::Provision => provision::handle(ctx, state, body).await.map(Reply::Wbxml),
        _ => Ok(Reply::NotImplemented),
    }
}
