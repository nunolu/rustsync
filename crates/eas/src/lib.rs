//! Exchange ActiveSync protocol model.
//!
//! - [`codepage`]: WBXML code pages and tag tokens (MS-ASWBXML).
//! - [`ProtocolVersion`]: the ActiveSync versions rustsync speaks.
//! - [`Command`]: ActiveSync commands and their base64 command codes.
//! - [`RequestParams`]: request parameters from the plain or base64-encoded
//!   query string (MS-ASHTTP 2.2.1.1.1).

pub mod codepage;
mod command;
mod request;
mod version;

pub use command::Command;
pub use request::{QueryError, RequestParams};
pub use version::ProtocolVersion;
