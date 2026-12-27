#!/bin/sh
# Install a published file-viewer release (zero Rust required, no sudo).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.sh | sh
#
# Environment:
#   FILE_VIEWER_VERSION=vX.Y.Z      Pin a specific release tag (default: latest stable release)
#   FILE_VIEWER_INSTALL_DIR=/path   Absolute install directory (default: $HOME/.local/bin)
set -eu

fail() { printf 'file-viewer install: %s\n' "$*" >&2; exit 1; }

if [ "$#" -eq 1 ] && [ "$1" = "--help" ]; then
  printf '%s\n' \
    'Usage: sh install.sh' \
    'FILE_VIEWER_VERSION=vX.Y.Z pins a public release tag (default: latest stable release).' \
    'FILE_VIEWER_INSTALL_DIR=/absolute/path overrides ~/.local/bin.'
  exit 0
fi
[ "$#" -eq 0 ] || fail 'unexpected arguments; use --help'

for cmd in curl uname awk grep tr mktemp chmod mv mkdir; do
  command -v "$cmd" >/dev/null 2>&1 || fail "missing required command: $cmd"
done

if command -v sha256sum >/dev/null 2>&1; then
  checksum() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
  checksum() { shasum -a 256 "$1" | awk '{print $1}'; }
else
  fail 'sha256sum or shasum is required'
fi

os=$(uname -s)
arch=$(uname -m)
case "$os/$arch" in
  Darwin/arm64|Darwin/aarch64) target=aarch64-apple-darwin ;;
  Darwin/x86_64|Darwin/amd64)  target=x86_64-apple-darwin ;;
  Linux/x86_64|Linux/amd64)    target=x86_64-unknown-linux-musl ;;
  *) fail "no prebuilt binary for $os/$arch (supported: macOS arm64/x86_64, Linux x86_64; install from source with: cargo install --git https://github.com/smarzban/file-viewer)" ;;
esac

repo_url='https://github.com/smarzban/file-viewer'
curl_https() {
  curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL "$@"
}

version=${FILE_VIEWER_VERSION:-}
if [ -z "$version" ]; then
  latest=$(curl_https -o /dev/null -w '%{url_effective}' "$repo_url/releases/latest") \
    || fail 'could not resolve latest stable release'
  case "$latest" in
    https://github.com/smarzban/file-viewer/releases/tag/*|https://github.com/smarzban/herdr-file-viewer/releases/tag/*)
      version=${latest##*/} ;;
    *) fail 'unexpected latest-release redirect' ;;
  esac
fi
printf '%s\n' "$version" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' \
  || fail 'FILE_VIEWER_VERSION must be a public release tag such as v1.19.0'

install_dir=${FILE_VIEWER_INSTALL_DIR:-${HOME:?HOME is required}/.local/bin}
case "$install_dir" in
  /*) ;;
  *) fail 'FILE_VIEWER_INSTALL_DIR must be an absolute path' ;;
esac
case "$install_dir" in
  *:*|*'
'*) fail 'installation directory cannot contain a colon or newline (PATH separators)' ;;
esac
while [ "$install_dir" != "/" ]; do
  case "$install_dir" in
    */) install_dir=${install_dir%/} ;;
    *) break ;;
  esac
done

dest="$install_dir/file-viewer"
[ ! -L "$dest" ] || fail "destination $dest is a symlink; use its package manager or set FILE_VIEWER_INSTALL_DIR"
[ ! -d "$dest" ] || fail "destination $dest is a directory"

work=$(mktemp -d "${TMPDIR:-/tmp}/file-viewer-install.XXXXXX")
staged=
cleanup() {
  rm -rf "$work"
  if [ -n "$staged" ]; then rm -f "$staged"; fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

base="$repo_url/releases/download/$version"
asset="file-viewer-$target"
legacy_asset="herdr-file-viewer-$target"

printf 'Downloading file-viewer %s for %s...\n' "$version" "$target"
if ! curl_https -o "$work/$asset" "$base/$asset"; then
  if curl_https -o "$work/$legacy_asset" "$base/$legacy_asset"; then
    asset="$legacy_asset"
  else
    fail "could not download $asset for $version"
  fi
fi
curl_https -o "$work/SHA256SUMS" "$base/SHA256SUMS" \
  || fail "could not download SHA256SUMS for $version"

expected=$(tr -d '\r' < "$work/SHA256SUMS" | grep -E "^[0-9a-fA-F]{64} [ *]$asset\$" | awk '{print tolower($1)}')
[ -n "$expected" ] || fail "missing checksum for $asset"
[ "$(printf '%s\n' "$expected" | awk 'END {print NR}')" = 1 ] || fail "duplicate checksum for $asset"

actual=$(checksum "$work/$asset" | awk '{print tolower($0)}')
[ "$actual" = "$expected" ] || fail "checksum mismatch for $asset; existing installation unchanged"
[ -s "$work/$asset" ] || fail "downloaded binary $asset is empty"
printf 'Verifying checksum... ok\n'

mkdir -p "$install_dir"
staged=$(mktemp "$install_dir/.file-viewer.XXXXXX")
cat "$work/$asset" > "$staged"
chmod 755 "$staged"
mv -f "$staged" "$dest"
staged=

printf '\nInstalled file-viewer %s to %s\n' "$version" "$dest"

case ":${PATH:-}:" in
  *":$install_dir:"*) ;;
  *)
    printf '\nNote: %s is not on your PATH. Add it to your shell profile:\n' "$install_dir"
    # shellcheck disable=SC2016
    printf '  export PATH="%s:$PATH"\n' "$install_dir"
    ;;
esac

printf '\nNext steps:\n'
printf '  file-viewer              # open in the current terminal\n'
if [ "$asset" != "$legacy_asset" ]; then
  printf '  file-viewer setup rex    # register Rex terminal actions and shortcuts\n'
fi
printf '  brew install glow git-delta bat   # optional renderers (macOS/Linuxbrew)\n'
