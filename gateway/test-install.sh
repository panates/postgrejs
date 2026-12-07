#!/bin/sh
# Tests install.sh with a release built from the binaries in dist/<arch>/ (amd64 or arm64), as
# root on Linux: an install to a prefix, a refused archive that does not match SHA256SUMS, and
# --systemd. Where systemd runs (CI's runner, not a container), it also starts the gateway's
# service, reloads it and stops it.
#
#   sudo gateway/test-install.sh
#
# CI runs it in the "Gateway images and installer" job of test.yml.
set -eu

cd "$(dirname "$0")"
[ "$(id -u)" = 0 ] || { echo "needs root" >&2; exit 1; }
case "$(uname -m)" in
  x86_64) arch=amd64 target=x86_64-unknown-linux-musl ;;
  aarch64 | arm64) arch=arm64 target=aarch64-unknown-linux-musl ;;
  *) echo "no binaries for $(uname -m)" >&2; exit 1 ;;
esac
# The gateway release gateway-v9.9.9, as install.sh names it from --version.
version=9.9.9
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# A release as the binaries job lays it out, and the service files as the tag holds them.
release="$tmp/release"
mkdir -p "$release"
for bin in postgrejs-gateway postgrejs-agent; do
  tar -C "dist/$arch" -czf "$release/$bin-$version-$target.tar.gz" "$bin"
done
(cd "$release" && sha256sum -- *.tar.gz >SHA256SUMS)
cp systemd/postgrejs-gateway.service systemd/postgrejs-agent.service "$release/"

# Run it with dash where there is one: the script is POSIX sh, and bash forgives what dash does not.
shell=$(command -v dash || command -v sh)

# Into a prefix of its own, no service.
"$shell" install.sh --from "$release" --version "$version" --prefix "$tmp/prefix" >"$tmp/out"
for bin in postgrejs-gateway postgrejs-agent; do
  "$tmp/prefix/bin/$bin" --version | grep -q "^$bin " || fail "$bin is not installed in the prefix"
done
grep -q "installed $tmp/prefix/bin/postgrejs-gateway" "$tmp/out" || fail "$(cat "$tmp/out")"

# An archive that does not match SHA256SUMS is refused, and nothing is installed from it.
tampered="$tmp/tampered"
cp -r "$release" "$tampered"
printf 'x' >>"$tampered/postgrejs-gateway-$version-$target.tar.gz"
if "$shell" install.sh --from "$tampered" --version "$version" --binary gateway --prefix "$tmp/other" 2>"$tmp/err"; then
  fail "installed an archive that does not match SHA256SUMS"
fi
grep -q "does not match SHA256SUMS" "$tmp/err" || fail "$(cat "$tmp/err")"
[ ! -e "$tmp/other/bin/postgrejs-gateway" ] || fail "the tampered binary was installed"

# The release's tag names the same version, and anything that is not a version is refused.
"$shell" install.sh --from "$release" --version "gateway-v$version" --binary agent --prefix "$tmp/tagged" >/dev/null
[ -x "$tmp/tagged/bin/postgrejs-agent" ] || fail "--version gateway-v$version installed nothing"
if "$shell" install.sh --from "$release" --version latest --prefix "$tmp/other" 2>"$tmp/err"; then
  fail "accepted --version latest"
fi
grep -q "takes a version such as" "$tmp/err" || fail "$(cat "$tmp/err")"

# An unknown option is an error, not ignored.
if "$shell" install.sh --frm "$release" 2>/dev/null; then fail "accepted --frm"; fi

# --systemd: the binaries in /usr/local/bin, the user, /etc/postgrejs and both services.
"$shell" install.sh --from "$release" --version "$version" --systemd >"$tmp/out"
id postgrejs >/dev/null || fail "no postgrejs user"
[ "$(stat -c '%U:%G %a' /etc/postgrejs)" = "root:postgrejs 750" ] ||
  fail "/etc/postgrejs is $(stat -c '%U:%G %a' /etc/postgrejs)"
for unit in postgrejs-gateway.service postgrejs-agent.service; do
  cmp -s "systemd/$unit" "/etc/systemd/system/$unit" || fail "$unit is not installed"
done
grep -q "systemctl enable --now postgrejs-gateway" "$tmp/out" || fail "$(cat "$tmp/out")"
# A second run replaces the binaries and keeps the user.
"$shell" install.sh --from "$release" --version "$version" --systemd >/dev/null

if [ ! -d /run/systemd/system ]; then
  echo "ok: install.sh ($(uname -m)); systemd is not running here, so the services were not started"
  exit 0
fi

systemd-analyze verify /etc/systemd/system/postgrejs-gateway.service /etc/systemd/system/postgrejs-agent.service

# A configuration with a password in it is the service's own, mode 0600.
cat >/etc/postgrejs/gateway.toml <<'EOF'
version = 1

[listen]
address = "127.0.0.1:18080"

[[upstream]]
address = "127.0.0.1:1"
monitor_url = "postgres://monitor:secret@127.0.0.1:1/postgres"

[metrics]
listen = "127.0.0.1:19090"
EOF
chown postgrejs:postgrejs /etc/postgrejs/gateway.toml
chmod 0600 /etc/postgrejs/gateway.toml

stop() { systemctl stop postgrejs-gateway 2>/dev/null || true; }
trap 'stop; rm -rf "$tmp"' EXIT
systemctl start postgrejs-gateway
ok=no
for _ in $(seq 100); do
  if curl -fs http://127.0.0.1:19090/healthz >/dev/null; then ok=yes; break; fi
  sleep 0.1
done
[ $ok = yes ] || { journalctl -u postgrejs-gateway --no-pager | tail -20; fail "the service does not answer /healthz"; }
systemctl is-active --quiet postgrejs-gateway || fail "the service is not active"

pid=$(systemctl show -p MainPID --value postgrejs-gateway)
[ "$(stat -c %U "/proc/$pid")" = postgrejs ] || fail "the service runs as $(stat -c %U "/proc/$pid")"
tr '\0' '\n' <"/proc/$pid/environ" | grep -qx "HOSTNAME=$(hostname)" || fail "HOSTNAME is not set"
grep -q '^Max open files *65536 ' "/proc/$pid/limits" || fail "$(grep 'open files' "/proc/$pid/limits")"

# systemctl reload sends SIGHUP, and the proxy reads the file again.
since=$(date '+%Y-%m-%d %H:%M:%S')
systemctl reload postgrejs-gateway
ok=no
for _ in $(seq 50); do
  if journalctl -u postgrejs-gateway --since "$since" --no-pager | grep -q 'reloaded the configuration'; then ok=yes; break; fi
  sleep 0.1
done
[ $ok = yes ] || { journalctl -u postgrejs-gateway --no-pager | tail -20; fail "reload logged nothing"; }
[ "$(systemctl show -p MainPID --value postgrejs-gateway)" = "$pid" ] || fail "reload restarted the process"

systemctl stop postgrejs-gateway
result=$(systemctl show -p Result --value postgrejs-gateway)
[ "$result" = success ] || fail "the service stopped with $result"

# The agent's sandbox leaves the filesystem read-only, and the agent still has to connect to
# PostgreSQL's socket in /var/run/postgresql. A socket that stands in for it, and a client run
# with the agent unit's own filesystem settings, as its user.
mkdir -p /run/pgjs-test
python3 -c '
import os, socket
s = socket.socket(socket.AF_UNIX)
s.bind("/run/pgjs-test/.s.PGSQL.5432")
os.chmod("/run/pgjs-test/.s.PGSQL.5432", 0o777)
s.listen(1)
s.accept()[0].sendall(b"ok")
' &
listener=$!
for _ in $(seq 50); do [ -S /run/pgjs-test/.s.PGSQL.5432 ] && break; sleep 0.1; done
properties=$(sed -nE 's/^(ProtectSystem|ProtectHome|PrivateTmp|PrivateDevices|NoNewPrivileges)=(.*)/-p \1=\2/p' \
  systemd/postgrejs-agent.service | tr '\n' ' ')
# shellcheck disable=SC2086 # one -p per property
systemd-run --quiet --wait --pipe --uid=postgrejs --gid=postgrejs $properties \
  python3 -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect("/run/pgjs-test/.s.PGSQL.5432"); print(s.recv(2).decode())' \
  >"$tmp/socket" || fail "the agent's sandbox cannot connect to a Unix socket"
wait "$listener"
[ "$(cat "$tmp/socket")" = ok ] || fail "the socket answered '$(cat "$tmp/socket")'"
rm -rf /run/pgjs-test

echo "ok: install.sh and the gateway's service ($(uname -m))"
