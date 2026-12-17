#!/usr/bin/env sh
set -eu

fail() { echo "wayroom: $*" >&2; exit 1; }
usage() {
  echo "Usage: sh install.sh [--source | --archive FILE | --repo OWNER/REPO]"
  echo "Default: build from this checkout unless WAYROOM_REPO is set."
}
repo=${WAYROOM_REPO:-}
version=${WAYROOM_VERSION:-latest}
bin=${WAYROOM_INSTALL_DIR:-${XDG_BIN_HOME:-$HOME/.local/bin}}
doc=${WAYROOM_DOC_DIR:-$bin/../share/doc/wayroom}
case ${1:-} in
  -h|--help) usage; exit 0 ;;
  --source) [ "$#" = 1 ] || fail "unexpected arguments"; mode=source ;;
  --repo) [ "$#" = 2 ] || fail "expected OWNER/REPO"; repo=$2; mode=download ;;
  --archive) [ "$#" = 2 ] || fail "expected an archive"; mode=archive ;;
  '') if [ -n "$repo" ]; then mode=download; else mode=source; fi ;;
  *) usage >&2; exit 1 ;;
esac
[ "$(uname -s)" = Linux ] || fail "Linux required"
case $(uname -m) in
  x86_64|amd64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) fail "supported architectures: x86_64 and aarch64" ;;
esac
fetch() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$2" "$1"
  else fail "install curl or wget"; fi
}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' INT TERM
if [ "$mode" = source ]; then
  root=$(CDPATH='' cd "$(dirname "$0")" && pwd)
  [ -f "$root/Cargo.toml" ] || fail "run from a Wayroom checkout or specify --repo OWNER/REPO"
  command -v cargo >/dev/null 2>&1 || fail "install stable Rust and Cargo first"
  (cd "$root" && RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,--push-state,--no-as-needed -C link-arg=-lEGL -C link-arg=-lwayland-client -C link-arg=-Wl,--pop-state" cargo build --release --locked --target-dir target)
  exe=$root/target/release/wayroom
else
  command -v sha256sum >/dev/null 2>&1 || fail "install coreutils for checksum verification"
  name=wayroom-linux-$arch.tar.gz
  if [ "$mode" = download ]; then
    case "$repo" in ?*/?*) ;; *) fail "expected OWNER/REPO" ;; esac
    base=https://github.com/$repo/releases
    if [ "$version" = latest ]; then base=$base/latest/download; else base=$base/download/$version; fi
    fetch "$base/$name" "$tmp/$name"
    fetch "$base/$name.sha256" "$tmp/$name.sha256"
  else
    cp "$2" "$tmp/$name"
    cp "$2.sha256" "$tmp/$name.sha256"
  fi
  hash=$(awk 'NR==1 {print $1}' "$tmp/$name.sha256")
  (cd "$tmp" && printf '%s  %s\n' "$hash" "$name" | sha256sum -c -) || fail "checksum mismatch"
  tar -xzf "$tmp/$name" -C "$tmp"
  root=$tmp
  exe=$root/wayroom
fi
"$exe" --version || fail "check CPU, glibc and runtime libraries with ldd"
mkdir -p "$bin" "$doc"
cp -R "$root/LICENSE" "$root/LICENSES" "$doc/"
if [ -d "$root/docs" ]; then cp -R "$root/docs" "$doc/"; fi
cp "$root/README.md" "$doc/"
if [ -d "$root/assets" ]; then cp -R "$root/assets" "$doc/"; fi
if [ -d "$root/skills/wayroom" ]; then
  mkdir -p "$doc/skills"
  cp -R "$root/skills/wayroom" "$doc/skills/"
fi
install -m 0755 "$exe" "$bin/wayroom"
echo "Installed $bin/wayroom"
case ":$PATH:" in *":$bin:"*) ;; *) echo "Add $bin to PATH" ;; esac
echo "Check your session with $bin/wayroom doctor"
echo "Optional agent skill ($bin/wayroom skill install)"
"$bin/wayroom" skill status || echo "Could not check the default skill directory." >&2
