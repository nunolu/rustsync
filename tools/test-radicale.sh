#!/bin/sh
# Starts a throw-away Radicale on 127.0.0.1:5232 for the integration tests:
#
#   tools/test-radicale.sh /tmp/rustsync-radicale
#   RUSTSYNC_TEST_DAV=http://127.0.0.1:5232/ cargo test -p rustsync --test radicale
#
# Needs Radicale 3 (pip install radicale). Authentication is off, so any user
# name works and each test uses its own; owner_only rights still keep users
# apart, as with IMAP authentication in production. Stop it with:
# kill "$(cat <dir>/pid)"
set -eu
dir=${1:-/tmp/rustsync-radicale}
mkdir -p "$dir/collections"
cat > "$dir/config" <<CONF
[server]
hosts = 127.0.0.1:5232
[auth]
type = none
[rights]
type = owner_only
[storage]
filesystem_folder = $dir/collections
CONF
python3 -m radicale --config "$dir/config" > "$dir/log" 2>&1 &
echo $! > "$dir/pid"
for _ in 1 2 3 4 5 6 7 8 9 10; do
    if python3 -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:5232/.web/')" 2>/dev/null; then
        exit 0
    fi
    sleep 1
done
echo "Radicale did not start:" >&2
cat "$dir/log" >&2
exit 1
