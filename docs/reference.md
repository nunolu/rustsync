# Behaviour reference

rustsync ports behaviour from **Z-Push 2.7.7**, pinned exactly:

| Item | Value |
|---|---|
| Repository | https://github.com/Z-Hub/Z-Push |
| Tag | `2.7.7` |
| Tag commit | `c5c8bdde144e70c86fafe6eef9a1c4e6b6d382dc` |
| Commit date | 2026-10-21 |
| Licence | AGPL-3.0 |

Get a local copy for reading:

```sh
git clone --depth 1 --branch 2.7.7 https://github.com/Z-Hub/Z-Push.git z-push-2.7.7
```

## Files that matter

| Area | Z-Push 2.7.7 path |
|---|---|
| WBXML code pages | `src/lib/wbxml/wbxmldefs.php` |
| WBXML codec | `src/lib/wbxml/wbxmldecoder.php`, `wbxmlencoder.php` |
| Command handlers | `src/lib/request/*.php` |
| Sync objects | `src/lib/syncobjects/*.php` |
| Version and command table | `src/lib/core/zpush.php` |
| IMAP backend | `src/backend/imap/` |
| CalDAV / CardDAV | `src/backend/caldav/`, `src/backend/carddav/` |
| Combined backend | `src/backend/combined/` |

## Golden fixtures

Device sessions are recorded against a stock Z-Push 2.7.7 install and stored under
`tests/fixtures/` (added in a later phase). Each fixture records the device, client
version, ActiveSync version, and the request and response WBXML.

## Not ported

Kopano/MAPI, LDAP, Maildir, vCard dirs, sticky notes, the SOAP webservice,
wincache and shared-memory IPC, and ActiveSync 1.0 to 12.1.
