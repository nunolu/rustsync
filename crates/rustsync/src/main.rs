//! rustsync: a native Exchange ActiveSync gateway.
//!
//! This binary is a placeholder during groundwork. The HTTP endpoint,
//! authentication and command handlers arrive in the protocol-core phase.

use std::process::ExitCode;

fn main() -> ExitCode {
    let version = env!("CARGO_PKG_VERSION");
    if let Some("--version" | "-V") = std::env::args().nth(1).as_deref() {
        println!("rustsync {version}");
        return ExitCode::SUCCESS;
    }
    eprintln!("rustsync {version}: not yet functional. See docs/plan.md for the roadmap.");
    ExitCode::FAILURE
}
