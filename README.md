# rustsync

A native Exchange ActiveSync gateway in Rust. Phones, tablets and Outlook sync mail,
calendar and contacts through it, while your existing servers keep the data: IMAP
(Dovecot), SMTP submission (Postfix) and CalDAV/CardDAV. It is built to sit next to
an ISPConfig 3 mail server without changing it.

**Status:** mail, push, contacts, calendar, tasks and meeting invitations (CardDAV and CalDAV, tested with Radicale), search and Find (mail and address list) and settings (including out of office over ManageSieve) work.
Install guide for an ISPConfig 3 server: [docs/install.md](docs/install.md). Not tested in production yet. Push benchmark against Z-Push: [docs/benchmark.md](docs/benchmark.md). See [docs/plan.md](docs/plan.md).

## Why

PHP gateways such as Z-Push hold one PHP worker per phone for every push (Ping)
request, often for an hour at a time. rustsync handles each parked device as a small
async task, so push for many devices fits in one small process.

## Scope

- ActiveSync 14.0, 14.1, 16.0 and 16.1
- IMAP, SMTP submission, CalDAV, CardDAV
- Behaviour ported from Z-Push 2.7.7 ([docs/reference.md](docs/reference.md))

## Releases

Prebuilt static x86_64 Linux binaries, bundled with the deployment files and the
install guide, are on the [releases page](https://github.com/nunolu/rustsync/releases).

## Building

```sh
cargo build --release
cargo test --workspace
```

Requires Rust 1.89 or newer.

## Licence

GNU Affero General Public License v3.0 only. See [LICENSE](LICENSE). rustsync ports
logic from [Z-Push](https://github.com/Z-Hub/Z-Push) (AGPL-3.0). "Z-Push" is a
trademark of Zarafa BV; rustsync is not affiliated with or endorsed by it.
