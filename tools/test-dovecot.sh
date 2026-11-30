#!/bin/sh
# Starts a throw-away Dovecot on 127.0.0.1:1143 (plain IMAP) with test users
# user1@example.org .. user9@example.org (passwords pw1 .. pw9), for the
# integration tests:
#
#   sudo tools/test-dovecot.sh /tmp/rustsync-dovecot
#   RUSTSYNC_TEST_IMAP=127.0.0.1:1143 cargo test -p rustsync --test dovecot
#
# Needs dovecot-imapd (Debian/Ubuntu) and root, because Dovecot switches to
# the mail user. With dovecot-managesieved and dovecot-sieve installed it
# also serves ManageSieve on 127.0.0.1:14190 (RUSTSYNC_TEST_SIEVE).
# Stop it with: doveadm -c <dir>/dovecot.conf stop
set -eu
dir=${1:-/tmp/rustsync-dovecot}
mkdir -p "$dir/mail" "$dir/run"
chmod 755 "$dir"
id vmail >/dev/null 2>&1 || useradd -M -s /usr/sbin/nologin vmail
chown vmail:vmail "$dir/mail"
: > "$dir/users"
for i in 1 2 3 4 5 6 7 8 9; do
    echo "user$i@example.org:{PLAIN}pw$i::::::" >> "$dir/users"
done
chmod 644 "$dir/users"
protocols=imap
if [ -e /usr/lib/dovecot/managesieve-login ]; then
    protocols="imap sieve"
fi
cat > "$dir/dovecot.conf" <<CONF
base_dir = $dir/run
protocols = $protocols
listen = 127.0.0.1
ssl = no
disable_plaintext_auth = no
auth_mechanisms = plain login
mail_location = maildir:$dir/mail/%d/%n
mail_uid = vmail
mail_gid = vmail
first_valid_uid = 1
log_path = $dir/dovecot.log
mail_max_userip_connections = 10000
service imap-login {
  inet_listener imap {
    port = 1143
  }
}
passdb {
  driver = passwd-file
  args = scheme=PLAIN username_format=%u $dir/users
}
userdb {
  driver = static
  args = uid=vmail gid=vmail home=$dir/mail/%d/%n
}
namespace inbox {
  inbox = yes
  separator = .
  mailbox Sent {
    special_use = \Sent
    auto = create
  }
  mailbox Trash {
    special_use = \Trash
    auto = create
  }
}
CONF
if [ "$protocols" != imap ]; then
    cat >> "$dir/dovecot.conf" <<CONF
service managesieve-login {
  inet_listener sieve {
    port = 14190
  }
}
plugin {
  sieve = file:~/sieve;active=~/.dovecot.sieve
}
CONF
fi
dovecot -c "$dir/dovecot.conf" >/dev/null 2>&1 </dev/null
echo "Dovecot listening on 127.0.0.1:1143 (config $dir/dovecot.conf)"
[ "$protocols" = imap ] || echo "ManageSieve listening on 127.0.0.1:14190"
