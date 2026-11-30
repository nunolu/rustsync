#!/bin/sh
# Checks the fail2ban filter against sample rustsync log lines:
#
#   tools/test-fail2ban.sh
#
# Needs fail2ban (apt install fail2ban). Every line of
# deploy/fail2ban/rustsync.test.log that holds a failed login must match,
# with the address the proxy saw, never one the client could have sent.
set -eu
cd "$(dirname "$0")/.."
log=deploy/fail2ban/rustsync.test.log
filter=deploy/fail2ban/filter.d/rustsync.conf
out=$(fail2ban-regex -v --datepattern '{NONE}' "$log" "$filter")
for ip in 203.0.113.5 203.0.113.6 203.0.113.7 203.0.113.8 198.51.100.8 2001:db8::9; do
    if ! printf '%s\n' "$out" | grep -q "^|  *$ip "; then
        echo "fail2ban filter did not find $ip" >&2
        printf '%s\n' "$out" >&2
        exit 1
    fi
done
for ip in 6.6.6.6 9.9.9.9 127.0.0.1; do
    if printf '%s\n' "$out" | grep -q "^|  *$ip "; then
        echo "fail2ban filter matched untrusted address $ip" >&2
        printf '%s\n' "$out" >&2
        exit 1
    fi
done
printf '%s\n' "$out" | grep -q "^Lines: 7 lines, 0 ignored, 6 matched, 1 missed" || {
    printf '%s\n' "$out" >&2
    exit 1
}
echo "fail2ban filter ok"
