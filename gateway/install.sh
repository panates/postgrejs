#!/bin/sh
# Installs postgrejs-gateway and postgrejs-agent from a GitHub Release of panates/postgrejs, after
# checking each archive against the release's SHA256SUMS. On Linux, --systemd also installs the
# services, the postgrejs user and /etc/postgrejs.
#
#   curl -fsSL https://www.postgrejs.com/gateway/install.sh | sh -s -- --systemd
#
# Options:
#   --version X.Y.Z    the gateway release to install, tagged gateway-vX.Y.Z (default: the latest)
#   --binary NAME      gateway, agent or all (default: all)
#   --prefix DIR       install the binaries to DIR/bin (default: /usr/local)
#   --systemd          install the systemd services as well (Linux, as root)
#   --from DIR         take the archives, SHA256SUMS and the service files from DIR instead of
#                      downloading them; the tests use it
#
# Linux on x86_64 and arm64 gets the static musl binaries, macOS on Apple silicon its own. Windows
# has install.ps1 beside this script, with the Windows services. The gateway is versioned apart from the npm
# packages: its releases are tagged gateway-v1.0.0 and on, the driver's v3.18.0 and on, and only
# the gateway's carry binaries.
#
# Everything is in functions and main runs on the last line, so a download cut off halfway runs
# nothing.
set -eu

REPO=panates/postgrejs
version=
tag=
binary=all
prefix=/usr/local
systemd=no
from=
work=

say() { printf '%s\n' "$*"; }
die() {
  printf 'install.sh: %s\n' "$*" >&2
  exit 1
}

usage() {
  say "install.sh [--version X.Y.Z] [--binary gateway|agent|all] [--prefix DIR] [--systemd] [--from DIR]"
  say "Installs postgrejs-gateway and postgrejs-agent from a GitHub Release of $REPO."
}

# `fetch url file` downloads url to file; fails quietly on an HTTP error.
fetch() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$2" "$1"
  else
    die "needs curl or wget"
  fi
}

# The version of the latest gateway release. /releases/latest is no help: it is the driver's
# release, which carries no binaries. So it asks the API for the newest releases and takes the
# first gateway-vX.Y.Z, newest first as the API lists them; a prerelease (gateway-v1.1.0-rc.1) is
# skipped. The API allows 60 unauthenticated requests an hour, one per install.
latest() {
  url="https://api.github.com/repos/$REPO/releases?per_page=100"
  list="$work/releases.json"
  fetch "$url" "$list" || die "cannot ask $url for the latest gateway release; pass --version"
  found=$(grep -o '"tag_name": *"gateway-v[0-9]*\.[0-9]*\.[0-9]*"' "$list" | head -1 |
    sed 's/.*"gateway-v\([^"]*\)"/\1/')
  [ -n "$found" ] || die "$REPO has no gateway release yet; the first is gateway-v1.0.0"
  printf '%s' "$found"
}

# The Rust target of this machine's binaries.
target() {
  os=$(uname -s)
  arch=$(uname -m)
  case "$os/$arch" in
    Linux/x86_64 | Linux/amd64) printf 'x86_64-unknown-linux-musl' ;;
    Linux/aarch64 | Linux/arm64) printf 'aarch64-unknown-linux-musl' ;;
    Darwin/arm64) printf 'aarch64-apple-darwin' ;;
    Darwin/x86_64) die "no binary for Intel Macs; build one with cargo build --release in gateway/" ;;
    *) die "no binary for $os on $arch; build one with cargo build --release in gateway/" ;;
  esac
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    die "needs sha256sum or shasum to check the download"
  fi
}

# `get name` puts the release file `name` in $work, from --from or the release.
get() {
  if [ -n "$from" ]; then
    [ -f "$from/$1" ] || die "$from/$1 does not exist"
    cp "$from/$1" "$work/$1"
  else
    fetch "https://github.com/$REPO/releases/download/$tag/$1" "$work/$1" ||
      die "cannot download $1 from release $tag"
  fi
}

# `service name` puts the service file `name` in $work, from --from or the release's tag.
service() {
  if [ -n "$from" ]; then
    [ -f "$from/$1" ] || die "$from/$1 does not exist"
    cp "$from/$1" "$work/$1"
  else
    fetch "https://raw.githubusercontent.com/$REPO/$tag/gateway/systemd/$1" "$work/$1" ||
      die "cannot download $1 for $tag"
  fi
}

install_binary() {
  bin=postgrejs-$1
  archive="$bin-$version-$2.tar.gz"
  get "$archive"
  expected=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' "$work/SHA256SUMS")
  [ -n "$expected" ] || die "SHA256SUMS lists no $archive"
  actual=$(sha256 "$work/$archive")
  [ "$actual" = "$expected" ] || die "$archive does not match SHA256SUMS: refusing to install it"
  tar -xzf "$work/$archive" -C "$work" "$bin"
  mkdir -p "$prefix/bin"
  # Through a temporary name and mv, so a running service keeps its old file until it restarts.
  cp "$work/$bin" "$prefix/bin/.$bin.new"
  chmod 0755 "$prefix/bin/.$bin.new"
  mv -f "$prefix/bin/.$bin.new" "$prefix/bin/$bin"
  say "installed $prefix/bin/$bin ($("$prefix/bin/$bin" --version))"
}

install_systemd() {
  [ "$(uname -s)" = Linux ] || die "--systemd is for Linux"
  [ "$(id -u)" = 0 ] || die "--systemd needs root"
  command -v systemctl >/dev/null 2>&1 || die "--systemd: this system has no systemctl"
  if ! id postgrejs >/dev/null 2>&1; then
    command -v useradd >/dev/null 2>&1 || die "--systemd: no useradd to create the postgrejs user with"
    nologin=$(command -v nologin || printf '/usr/sbin/nologin')
    useradd --system --user-group --no-create-home --home-dir /nonexistent --shell "$nologin" postgrejs
    say "created the system user postgrejs"
  fi
  # Root owns the directory and the postgrejs group reads it. A file in it that holds a password
  # must be the service's own and mode 0600: the binaries refuse one others can read.
  mkdir -p /etc/postgrejs
  chown root:postgrejs /etc/postgrejs
  chmod 0750 /etc/postgrejs
  for unit in $1; do
    service "$unit"
    if [ "$prefix" != /usr/local ]; then
      sed "s|/usr/local/bin/|$prefix/bin/|" "$work/$unit" >"$work/$unit.tmp"
      mv "$work/$unit.tmp" "$work/$unit"
    fi
    cp "$work/$unit" "/etc/systemd/system/$unit"
    chmod 0644 "/etc/systemd/system/$unit"
    say "installed /etc/systemd/system/$unit"
  done
  if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
  fi
}

main() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --version) version=${2:?--version needs a value}; shift 2 ;;
      --binary) binary=${2:?--binary needs a value}; shift 2 ;;
      --prefix) prefix=${2:?--prefix needs a value}; shift 2 ;;
      --from) from=${2:?--from needs a directory}; shift 2 ;;
      --systemd) systemd=yes; shift ;;
      -h | --help) usage; exit 0 ;;
      *) die "unknown option $1; see --help" ;;
    esac
  done
  case "$binary" in
    gateway | agent) names=$binary ;;
    all) names="gateway agent" ;;
    *) die "--binary takes gateway, agent or all" ;;
  esac
  # 1.0.0, v1.0.0 and gateway-v1.0.0 all name the same release.
  version=${version#gateway-}
  version=${version#v}
  case "$version" in
    '' | [0-9]*.[0-9]*.[0-9]*) ;;
    *) die "--version takes a version such as 1.0.0, not $version" ;;
  esac
  target=$(target)
  if [ -z "$version" ] && [ -n "$from" ]; then
    die "--from needs --version, to name the archives"
  fi
  if [ "$systemd" = yes ] && [ "$(id -u)" != 0 ]; then
    die "--systemd needs root"
  fi

  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  trap 'exit 1' INT TERM
  if [ -z "$version" ]; then
    version=$(latest)
  fi
  tag=gateway-v$version
  say "postgrejs gateway $version for $target"
  get SHA256SUMS
  units=
  for name in $names; do
    install_binary "$name" "$target"
    units="$units postgrejs-$name.service"
  done
  if [ "$systemd" = yes ]; then
    install_systemd "$units"
    say ""
    say "Next: write /etc/postgrejs/<gateway|agent>.toml, as described at"
    say "https://www.postgrejs.com/docs/guides/gateway/configuration, then"
    for name in $names; do
      say "  systemctl enable --now postgrejs-$name"
    done
  fi
}

main "$@"
