# Push benchmark: rustsync against Z-Push 2.7.7

Measured on 29 November 2026. The point of the rewrite is the cost of devices that
sit in Ping waiting for mail, so that is what this measures.

## Set-up

- One machine: 4 vCPU, 16 GB RAM, Linux 6.18.
- Dovecot 2.3.21 (Ubuntu 24.04 package), maildir, `tools/test-dovecot.sh` style
  configuration with more users and higher process and connection limits.
- rustsync release build, `[push]` defaults, SQLite state.
- Z-Push 2.7.7 with the IMAP backend and the file state machine, PHP 8.3 php-fpm
  (`pm = ondemand`, `pm.max_children = 600`), nginx in front with a 3700 s FastCGI
  read timeout.
- Client: `crates/rustsync/examples/push_bench.rs`. Each simulated device runs
  Provision, FolderSync and a full Sync of its INBOX, then Pings the INBOX with a
  900 s heartbeat and syncs again after Status 2, as a phone does. ActiveSync 14.0,
  the highest version Z-Push 2.7.7 advertises. Two devices per user.
- Once every device waits, 20 users get one new message each over IMAP APPEND,
  200 ms apart, and the tool times each device's Ping answer.
- Memory is the PSS sum (`/proc/<pid>/smaps_rollup`) of the gateway's processes
  (rustsync, or php-fpm plus nginx) and of Dovecot's processes, taken 10 s after the
  last wake-up. CPU is user plus system time, including reaped children, over the
  following 120 s while every device waits. Each gateway ran alone, with php-fpm
  restarted between runs so that no Pings were left over.

```sh
cargo build --release --example push_bench
target/release/examples/push_bench --url 127.0.0.1:8080 --users 1000 --devices 2 \
    --heartbeat 900 --imap 127.0.0.1:1143 --wake 20 --hold 200
```

## Results

| | rustsync 200 | rustsync 1000 | rustsync 2000 | Z-Push 200 | Z-Push 500 |
|---|---:|---:|---:|---:|---:|
| Gateway memory | 18 MiB | 57 MiB | 104 MiB | 1261 MiB | 3161 MiB |
| Dovecot memory | 124 MiB | 532 MiB | 1058 MiB | 34 MiB | 34 MiB |
| Total per device | 0.71 MiB | 0.59 MiB | 0.58 MiB | 6.5 MiB | 6.4 MiB |
| CPU while waiting, per 120 s | 0.04 s | 0.03 s | 0.09 s | 15.9 s | 42.5 s |
| New mail to Ping answer, median | 0.50 s | 0.50 s | 0.50 s | 2.6 s | 26.4 s |
| New mail to Ping answer, max | 0.53 s | 0.53 s | 0.54 s | 14.8 s | 28.1 s |
| Time to set up all devices | 5 s | 22 s | 41 s | 25 s | 59 s |

An idle rustsync process uses 6 MiB. Each waiting device costs it about 50 KiB.

### What the numbers mean

- **Memory.** Z-Push holds one PHP worker of about 6 MiB per waiting device for the
  whole heartbeat. rustsync holds one async task and one IMAP connection per
  device, and Dovecot runs one `imap` process of about 0.5 MiB per connection. That
  process is now the larger share, but the total is still about a tenth of
  Z-Push's. With 600 workers allowed, Z-Push would stop taking new Pings at 600
  devices; rustsync has no such limit.
- **CPU.** Z-Push's IMAP backend wakes every 30 s per device, logs in to Dovecot
  again and asks for STATUS, so it uses CPU in proportion to the devices even when no
  mail arrives (about 35% of one core at 500 devices, two thirds of it in Dovecot).
  rustsync waits in IMAP IDLE with NOTIFY and uses no CPU until something changes.
- **Latency.** rustsync answers about 0.5 s after the message lands. That is
  Dovecot's own delay (it batches mailbox change events for 500 ms); rustsync adds
  a few milliseconds. Z-Push only notices at its next 30 s poll, so its delay is
  anywhere from 0 to 30 s, and longer when the machine is busy.

## Things a deployment needs

- **Raise `fs.inotify.max_user_instances`.** Every Dovecot `imap` process runs as
  the mail user (vmail on ISPConfig) and takes one inotify instance; the kernel
  default is 128 per user. Past that, Dovecot logs "Inotify instance limit for user
  … exceeded, disabling" and falls back to checking every 30 s, so push slows to
  Z-Push's speed. A first run hit this at about 130 devices: the slowest Ping
  answers took 7 s and Dovecot's CPU went up. Set for example
  `fs.inotify.max_user_instances = 8192` in `/etc/sysctl.d/`. This changes only
  the kernel, not Dovecot's configuration.
- **Dovecot's per-user connection limit.** `mail_max_userip_connections` (default
  10) counts connections per user and source address. rustsync connects from
  localhost, so a user's waiting devices, Roundcube and any other local client share
  those 10.
- **Process limits.** Dovecot's `service imap { process_limit }` (default 1024) caps
  the number of devices that can wait at once.

## Not done yet

- **Dovecot hibernation.** Dovecot can move an idle IMAP connection out of its
  `imap` process (`imap_hibernate_timeout`), which would remove most of Dovecot's
  0.5 MiB per device. Tested with Dovecot 2.3.21: it hibernates a plain IDLE but never
  a connection that has used NOTIFY. A Ping that watches only the INBOX, which is the
  usual case, could use SELECT and IDLE instead of NOTIFY and become hibernatable.
  This would be optional tuning for servers that enable hibernation.
- **Sharing one connection per user.** Two devices of the same user could share one
  IMAP watch instead of holding one each.
