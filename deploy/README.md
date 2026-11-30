# Deployment files

Configuration for running rustsync on an ISPConfig 3 server. The install guide,
[docs/install.md](../docs/install.md), says where each file goes.

| File | Installs to |
|---|---|
| `systemd/rustsync.service` | `/etc/systemd/system/` |
| `sysctl.d/90-rustsync.conf` | `/etc/sysctl.d/` |
| `ispconfig/apache-directives.conf` | the site's "Apache Directives" in ISPConfig |
| `ispconfig/nginx-directives.conf` | the site's "nginx Directives" in ISPConfig |
| `fail2ban/filter.d/rustsync.conf` | `/etc/fail2ban/filter.d/` |
| `fail2ban/jail.d/rustsync.local` | `/etc/fail2ban/jail.d/` |
| `radicale/config`, `radicale/rights` | `/etc/radicale/` |
| `radicale/radicale.service` | `/etc/systemd/system/` |
| `roundcube/carddav.config.inc.php` | `<roundcube>/plugins/carddav/config.inc.php` |
| `roundcube/calendar.config.inc.php` | `<roundcube>/plugins/calendar/config.inc.php` |

`fail2ban/rustsync.test.log` holds sample log lines for `tools/test-fail2ban.sh`.
