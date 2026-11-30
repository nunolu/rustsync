//! rustsync: a native Exchange ActiveSync gateway.
//!
//! The library holds the whole server so that tests and fuzz targets can
//! reach it; `main.rs` only reads the configuration and starts it.

pub mod auth;
pub mod compose;
pub mod config;
pub mod contact;
pub mod dav;
pub mod event;
pub mod handlers;
pub mod hierarchy;
pub mod http;
pub mod imap;
pub mod loopdetect;
pub mod mail;
pub mod meeting;
pub mod push;
pub mod recur;
pub mod smtp;
pub mod state;
pub mod task;
pub mod tz;
pub mod vobject;
