# rustsync: guide for Claude Code sessions

rustsync is a native Exchange ActiveSync (EAS) gateway written in Rust. Devices talk
ActiveSync to it. It talks IMAP to Dovecot, SMTP submission to Postfix, and
CalDAV/CardDAV to a DAV server. It is built for an ISPConfig 3 mail server and must
never require changes to ISPConfig, Dovecot or Postfix.

## Behaviour reference: Z-Push 2.7.7

- Reference implementation: **Z-Push 2.7.7**, tag `2.7.7` of
  https://github.com/Z-Hub/Z-Push, tag commit `c5c8bdde144e70c86fafe6eef9a1c4e6b6d382dc`
  (21 Oct 2026). See `docs/reference.md`.
- When porting behaviour (status codes, element order, device workarounds), read the
  matching Z-Push 2.7.7 file and cite it in the commit message or a code comment,
  e.g. `// Ported from Z-Push 2.7.7 lib/request/foldersync.php`.
- Do not port anything outside scope: Kopano/MAPI, LDAP, Maildir, vCard dirs,
  sticky notes, SOAP webservice, wincache/shared-memory IPC, ActiveSync below 14.0.
- Ported logic makes this a derivative work of Z-Push: the project stays
  **AGPL-3.0-only**. Do not add code under an incompatible licence.

## Scope

- ActiveSync versions 14.0, 14.1, 16.0, 16.1.
- Backends: IMAP (Dovecot), SMTP submission (Postfix, port 587), CalDAV, CardDAV.
- Auth: HTTP Basic, verified by IMAP LOGIN against Dovecot.
- Clients that must work: iOS Mail and Outlook mobile (iOS/Android). Outlook mobile
  syncs through Microsoft's cloud, so its support is unconfirmed until tested.
  Spark does not speak ActiveSync and is out of scope.

## Target environment

- ISPConfig 3 with Postfix and Dovecot; ISPConfig's vhost terminates TLS and
  proxies `/Microsoft-Server-ActiveSync` to rustsync on localhost.
- CalDAV/CardDAV server: **Radicale**, with IMAP auth against Dovecot. Roundcube
  uses RCMCardDAV and a CalDAV calendar plugin against the same Radicale.
  Integration tests target Radicale.

## Layout

- `crates/wbxml`: WBXML 1.3 codec, ActiveSync subset only, code-page agnostic.
- `crates/eas`: protocol model: code pages (generated), versions, commands, query parsing.
- `crates/rustsync`: the server, as a library (for tests and fuzz targets) plus `main.rs`.
- `fuzz/`: cargo-fuzz targets (separate workspace, nightly toolchain).
- `docs/`: plan, reference pin, architecture notes.
- `tools/gen_codepages.py`: regenerates `crates/eas/src/codepage.rs` from Z-Push 2.7.7.
  Never edit `codepage.rs` by hand.

## Commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
RUSTDOCFLAGS=-Dwarnings cargo doc --workspace --no-deps
cargo deny check                      # licences and advisories
cd fuzz && cargo +nightly fuzz run wbxml_decode -- -max_total_time=60
cd fuzz && cargo +nightly fuzz run query_parse -- -max_total_time=60
cd fuzz && cargo +nightly fuzz run mail_convert -- -max_total_time=60
cd fuzz && cargo +nightly fuzz run search_query -- -max_total_time=60
cd fuzz && cargo +nightly fuzz run sieve_parse -- -max_total_time=60
cd fuzz && cargo +nightly fuzz run autodiscover_request -- -max_total_time=60
```

CI runs all of these. A change is done only when they all pass.

## Rules

- Edition 2024, MSRV in `Cargo.toml`. `unsafe` is forbidden workspace-wide.
- No `unwrap`/`expect` outside tests. Errors are typed enums per crate.
- Every parser of untrusted input (WBXML, MIME, iCal, vCard, HTTP) gets limits and a
  fuzz target.
- New protocol behaviour comes with a test, preferably a golden WBXML fixture
  recorded from a real device against Z-Push 2.7.7.
- Work on a branch and open a pull request. Never push new work to `main` directly.
- Commits are authored and committed as `nunolu <16239321+nunolu@users.noreply.github.com>`,
  with no `Co-Authored-By` trailer.
- Merge a pull request once CI is green by fast-forwarding `main` to its head
  (`git push origin <branch>:main`), so every commit keeps its author. Do not use
  GitHub's merge or squash buttons: they create commits authored by someone else.
