# Installing rustsync on an ISPConfig 3 server

This guide puts rustsync next to an existing ISPConfig 3 mail server (Postfix,
Dovecot, Apache or nginx, Roundcube). Nothing in ISPConfig, Dovecot or Postfix has to
change. The files it refers to are in [`deploy/`](../deploy).

```
phone ──HTTPS──▶ ISPConfig vhost ──HTTP──▶ rustsync (127.0.0.1:8080)
                 (TLS, /Microsoft-             ├─ IMAP ─────▶ Dovecot (143)
                  Server-ActiveSync)           ├─ SMTP 587 ─▶ Postfix submission
                                               ├─ ManageSieve 4190 ─▶ Dovecot
                                               └─ HTTP ─────▶ Radicale (127.0.0.1:5232)
Roundcube ── IMAP, SMTP, ManageSieve, and CardDAV/CalDAV to the same Radicale
```

Every login is the user's own mail address and password, checked by Dovecot. rustsync
stores no passwords; its database holds only device and sync state.

The examples use `mail.example.org` for the host name on the server's TLS
certificate. Use yours.

## 1. Check the server

```sh
doveconf -n | head -1                 # Dovecot 2.3 (2.4 also works)
printf 'a CAPABILITY\r\na LOGOUT\r\n' | nc 127.0.0.1 143 | grep -o 'NOTIFY'
ss -ltn | grep -E ':(143|587|4190) '  # IMAP, submission, ManageSieve
apache2ctl -M 2>/dev/null | grep proxy_http || nginx -v
```

- **NOTIFY** lets one IMAP connection per waiting device watch all its folders.
  Without it rustsync falls back to polling with STATUS.
- **Port 4190** (ManageSieve) is needed for out of office set from a phone. ISPConfig
  usually has it already for Roundcube's managesieve plugin. Without it everything
  else works and phones show out of office as off.
- If **Z-Push** is installed, it owns `/Microsoft-Server-ActiveSync` (for example
  `/etc/apache2/conf-enabled/z-push.conf`). Disable it when you switch (step 6).

## 2. Install the binary

### From a release (recommended)

Each [release](https://github.com/nunolu/rustsync/releases) has a static x86_64 Linux
binary that runs on any distribution, bundled with the files from `deploy/` and this
guide. Download the archive and `SHA256SUMS` from the release page, then:

```sh
sha256sum -c SHA256SUMS
tar xzf rustsync-*-x86_64-linux-musl.tar.gz
cd rustsync-*-x86_64-linux-musl
sudo install -m 0755 rustsync /usr/local/bin/rustsync
rustsync --version
```

Run the rest of this guide from that directory: it has the same layout as the
repository. To update later: unpack the new release, install the binary,
`systemctl restart rustsync`.

### From source

rustsync needs Rust 1.89 or newer; Debian's packaged Rust is older, so use rustup.
Build as an ordinary user, not root:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"
git clone https://github.com/nunolu/rustsync.git && cd rustsync
cargo build --release --locked
sudo install -m 0755 target/release/rustsync /usr/local/bin/rustsync
rustsync --version
```

The build needs a C compiler for the bundled SQLite (`apt install build-essential`).
To update later: `git pull`, build again, install, `systemctl restart rustsync`.

## 3. Configure

```sh
sudo install -d -m 0755 /etc/rustsync
sudo install -m 0644 rustsync.example.toml /etc/rustsync/rustsync.toml
sudoedit /etc/rustsync/rustsync.toml
```

The example is commented. On an ISPConfig server change:

| Setting | Value |
|---|---|
| `[imap] host`, `security` | `127.0.0.1`, `none`: Dovecot accepts plaintext logins from localhost |
| `[smtp] host` | the certificate's host name (`mail.example.org`), STARTTLS on 587; ISPConfig requires TLS before AUTH |
| `[sieve] host` | the same host name, port 4190, STARTTLS. Leave the section out without ManageSieve |
| `[dav] timezone` | the server's users' zone, e.g. `Europe/Luxembourg` |
| `[dav] gal` | shared directory address books, if you make them (step 7) |
| `[autodiscover] url` | `https://mail.example.org/Microsoft-Server-ActiveSync`, the URL phones are sent to |
| `[state] path` | keep `/var/lib/rustsync/state.db`; the systemd unit creates the directory |

Check it:

```sh
rustsync --config /etc/rustsync/rustsync.toml --check-config
```

The configuration holds no secrets, so it can stay world-readable.

## 4. Kernel limit for push

Each device waiting for push keeps one Dovecot IMAP connection that watches its
folders with inotify. ISPConfig stores every mailbox as the `vmail` user, so the
default of 128 inotify instances per user runs out after a few dozen devices and
Dovecot quietly falls back to checking every 30 seconds.

```sh
sudo install -m 0644 deploy/sysctl.d/90-rustsync.conf /etc/sysctl.d/
sudo sysctl --system
```

### Dovecot limits (only for many devices)

The defaults are fine for a family or a small office. Know where the limits are:

- `mail_max_userip_connections` (default 10) counts IMAP connections per user and
  source address. rustsync, Roundcube and Radicale all connect from 127.0.0.1, so a
  user's waiting devices and open webmail tabs share it. One waiting device holds one
  connection; a sync briefly opens another. Someone with three phones and Roundcube
  open can reach 10.
- The imap service's `process_limit` (default 1024) caps how many devices can wait
  at once, server-wide.

Check with `doveconf mail_max_userip_connections` and `doveconf -n service imap`. If you
raise them, do it the ISPConfig way so an update doesn't undo it: recent ISPConfig
versions end `dovecot.conf` with `!include_try conf.d/99-ispconfig-custom-config.conf`
(check with `grep include /etc/dovecot/dovecot.conf`); put overrides in that file.

## 5. Run rustsync

```sh
sudo install -m 0644 deploy/systemd/rustsync.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now rustsync
systemctl status rustsync
journalctl -u rustsync -f
```

The unit runs rustsync as a dynamic system user with a hardened sandbox; only
`/var/lib/rustsync` is writable. A stop answers waiting push requests at once, and the
devices reconnect when it is back.

For more detail in the log: `systemctl edit rustsync`, add
`Environment=RUST_LOG=rustsync=debug` under `[Service]`, restart.

## 6. Publish it through the ISPConfig site

Pick the ISPConfig website whose host name is on the certificate the phones will use
(the mail host, `mail.example.org`). In **Sites > Website > Options**, paste one of:

- Apache: [`deploy/ispconfig/apache-directives.conf`](../deploy/ispconfig/apache-directives.conf)
  into **Apache Directives** (needs `a2enmod proxy proxy_http`)
- nginx: [`deploy/ispconfig/nginx-directives.conf`](../deploy/ispconfig/nginx-directives.conf)
  into **nginx Directives**

The proxy timeout in both is 3660 s: a phone holds a push request open for up to
`[push] max_heartbeat` (3540 s), and a shorter timeout turns push into polling. If you
lower `max_heartbeat`, the timeout can stay.

With Apache, each waiting phone holds one Apache worker for as long as it waits.
`MaxRequestWorkers` (150 by default with mpm_event) must leave room for them on top
of normal web traffic. nginx has no such limit.

If Z-Push was installed, disable it now (`a2disconf z-push && systemctl reload apache2`,
or remove its location from the nginx site).

Test from outside:

```sh
curl -si -X OPTIONS https://mail.example.org/Microsoft-Server-ActiveSync | head -1
# HTTP/1.1 401 Unauthorized
curl -si -u 'user@example.org' -X OPTIONS https://mail.example.org/Microsoft-Server-ActiveSync \
  | grep -i ms-asprotocolversions
# ms-asprotocolversions: 14.0,14.1,16.0,16.1
```

### Autodiscover

With Autodiscover a user types only their address and password; the phone finds the
server itself. iOS Mail asks `https://autodiscover.<domain>/autodiscover/autodiscover.xml`
(and the same path on `<domain>`), logging in with the address and password, and
rustsync answers with `[autodiscover] url`. Outlook also tries the unauthenticated
`/autodiscover/autodiscover.json` form, which rustsync answers the same way.

For each mail domain:

1. Add a DNS record `autodiscover.<domain>` pointing at the server (a CNAME to
   `mail.example.org` is simplest).
2. In ISPConfig, add `autodiscover.<domain>` to the mail host's site under
   **Sites > Aliasdomain for Website**. The directives above already cover
   `/autodiscover/`, and the site's Let's Encrypt certificate picks up the alias.

Test it:

```sh
curl -s -u 'user@example.org' -H 'Content-Type: text/xml' \
  --data '<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006"><Request><EMailAddress>user@example.org</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema></Request></Autodiscover>' \
  https://autodiscover.example.org/autodiscover/autodiscover.xml | grep -o '<Url>[^<]*'
# <Url>https://mail.example.org/Microsoft-Server-ActiveSync
```

Without Autodiscover, users enter the server name by hand (step 11).

## 7. Radicale (contacts and calendars)

rustsync keeps contacts, calendars and tasks in a CalDAV/CardDAV server; Roundcube reads
the same data. Radicale logs users in through Dovecot, like everything else. Without
it (leave out `[dav]`) phones sync mail only.

Install Radicale 3.9 in its own virtualenv (Debian 12's package, 3.1, lacks the IMAP
login and its cache):

```sh
sudo apt install python3-venv
sudo python3 -m venv /opt/radicale
sudo /opt/radicale/bin/pip install 'radicale==3.9.2'
sudo install -d -m 0755 /etc/radicale
sudo install -m 0644 deploy/radicale/config deploy/radicale/rights /etc/radicale/
sudo install -m 0644 deploy/radicale/radicale.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now radicale
curl -s -o /dev/null -w '%{http_code}\n' -u 'user@example.org' -X PROPFIND http://127.0.0.1:5232/
# 207
```

[`deploy/radicale/config`](../deploy/radicale/config) explains each setting. The ones
rustsync depends on:

- `[auth] cache_logins = True`: rustsync makes several DAV requests per sync and checks
  each address book and calendar every `[dav] poll_interval` seconds while a device
  waits. Without the cache each request is a Dovecot login.
- `lc_username = True`: the same address in another case would otherwise be another
  set of collections.
- `max_connections = 64`: Radicale's default of 8 is too few once a few devices wait.
- The rights file gives each user their own collections only, as `owner_only` does.

rustsync creates a "Contacts" address book and a "Calendar" calendar (events and tasks)
for a user who has none, the first time their phone syncs.

**Shared address list (optional).** Phones search the address list (GAL) in the
user's own address books. To let everyone in a domain find each other, fill an address
book at `/directory/<domain>/` (the rights file shows how to give one account write
access, e.g. from Roundcube or Thunderbird), and list it in rustsync's config:

```toml
[dav]
gal = ["/directory/example.org/"]
```

Users of other domains can't read it. rustsync skips a listed book the user can't read,
with a warning in the log, so one list can name every domain's directory, at the cost of
a warning per search; with many domains, keep the list short.

**Back up `/var/lib/radicale`** (it is `/var/lib/private/radicale` behind the symlink):
it holds the users' contacts and calendars, and nothing else has a copy.

## 8. Roundcube

**Contacts: RCMCardDAV.** Install it with composer in the Roundcube directory
(`/usr/share/roundcube` with Debian's package, `/opt/roundcube` or similar otherwise):

```sh
cd /path/to/roundcube
sudo -u www-data composer require --update-no-dev -o roundcube/carddav
sudo install -m 0644 /path/to/rustsync/deploy/roundcube/carddav.config.inc.php plugins/carddav/config.inc.php
```

Add `'carddav'` to `$config['plugins']` in Roundcube's `config/config.inc.php` if the
installer did not. Users then see their Radicale address books, including the one
their phone syncs, without any setup of their own.

**Calendar.** Kolab's calendar plugin has a CalDAV driver. Copy `calendar`,
`libcalendaring` and `libkolab` from a
[roundcubemail-plugins-kolab](https://git.kolab.org/diffusion/RPK/) release into
Roundcube's `plugins/`, install libkolab's PHP dependencies (see its `composer.json`),
and use [`deploy/roundcube/calendar.config.inc.php`](../deploy/roundcube/calendar.config.inc.php)
as `plugins/calendar/config.inc.php`. This pairing has not been tested with Radicale
yet; check that an event made in Roundcube reaches a phone and back.

## 9. Out of office

With `[sieve]` set, a phone's out of office turns into a `vacation` rule in the user's
active Sieve script, between `# rustsync-oof` marker lines placed after the script's
`require` lines. Roundcube's filters in the same script keep working, and ISPConfig's
own `sieve_before` / `sieve_after` scripts are not touched.

One caveat: if a user edits filters in ISPConfig's own mail-filter page, ISPConfig may
rewrite the script and drop the rule. Setting out of office again from the phone puts it
back.

## 10. fail2ban

rustsync logs each rejected login with the client address the proxy passed on:

```
WARN rustsync::auth: authentication failed for user="bob@example.org" peer=127.0.0.1:60182 forwarded_for=203.0.113.5
```

```sh
sudo install -m 0644 deploy/fail2ban/filter.d/rustsync.conf /etc/fail2ban/filter.d/
sudo install -m 0644 deploy/fail2ban/jail.d/rustsync.local /etc/fail2ban/jail.d/
sudo fail2ban-client reload
sudo fail2ban-client status rustsync
```

The filter bans the address the proxy appended to `X-Forwarded-For`, never one the client
sent. Two things to keep in mind:

- Keep `127.0.0.1` in fail2ban's `ignoreip` (its default). Dovecot sees every rustsync,
  Radicale and Roundcube login as coming from localhost, so if the Dovecot jail ever
  banned 127.0.0.1 every device would be cut off.
- Outlook mobile connects from Microsoft's cloud, so its users share a few addresses.
  The jail allows 10 failures in 10 minutes; one stale password on one phone can still
  get those addresses banned for every Outlook user. Raise `maxretry` or add Microsoft's
  ranges to `ignoreip` if you use Outlook mobile.

## 11. Set up a phone

**iOS Mail:** Settings > Mail > Accounts > Add Account > Microsoft Exchange. Enter the
mail address, choose *Sign In* and enter the password; with Autodiscover set up that is
all. Otherwise choose *Configure Manually* and enter server `mail.example.org`, user
name the full mail address, domain empty. Choose which of
Mail, Contacts, Calendars, Reminders and Notes to sync (notes are not supported).

**Outlook mobile:** Add account, enter the address, choose *Exchange* and the advanced
settings with the same server and login. Outlook syncs through Microsoft's servers,
which connect to yours; it is not yet confirmed to work with rustsync.

### Moving devices from Z-Push

rustsync does not read Z-Push's state. A phone that kept its account sees its sync
state rejected and syncs everything again, which works but takes a while on large
mailboxes. If a phone gets stuck, delete the account on it and add it again.

## Files and backups

| Path | What | Back up? |
|---|---|---|
| `/usr/local/bin/rustsync` | the binary | no, reinstall |
| `/etc/rustsync/rustsync.toml` | configuration | yes |
| `/var/lib/rustsync/state.db` | device and sync state | optional; losing it makes devices sync everything again |
| `/etc/radicale/` | Radicale configuration and rights | yes |
| `/var/lib/radicale/` | contacts and calendars | **yes** |
