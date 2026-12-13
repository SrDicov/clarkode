#!/bin/sh
# Clarkode installer: one static musl binary, no toolchain needed.
#   curl -fsSL https://raw.githubusercontent.com/SrDicov/clarkode/master/install.sh | sh
#   ./install.sh --binary target/x86_64-unknown-linux-musl/release/clarkode
# Env: CLARKODE_INSTALL_DIR (default ~/.local/bin), CLARKODE_BASE_URL (mirror).
set -eu

INSTALL_DIR=${CLARKODE_INSTALL_DIR:-$HOME/.local/bin}
BASE_URL=${CLARKODE_BASE_URL:-https://github.com/SrDicov/clarkode/releases/latest/download}
binary=

while [ $# -gt 0 ]; do
    case $1 in
        --binary) [ $# -ge 2 ] || { echo "install: --binary needs a path" >&2; exit 1; }; binary=$2; shift 2 ;;
        -h|--help) echo "usage: install.sh [--binary <path>]  (env: CLARKODE_INSTALL_DIR, CLARKODE_BASE_URL)"; exit 0 ;;
        *) echo "install: unknown option $1" >&2; exit 1 ;;
    esac
done

case $(uname -s) in
    Linux) ;;
    *) echo "install: only Linux is supported (static musl binaries)" >&2; exit 1 ;;
esac
case $(uname -m) in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) echo "install: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
asset=clarkode-$arch-musl
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if [ -n "$binary" ]; then
    cp "$binary" "$tmp/$asset"
else
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$BASE_URL/$asset" -o "$tmp/$asset"
        curl -fsSL "$BASE_URL/SHA256SUMS" -o "$tmp/SHA256SUMS" 2>/dev/null || true
    elif command -v wget >/dev/null 2>&1; then
        wget -q "$BASE_URL/$asset" -O "$tmp/$asset"
        wget -q "$BASE_URL/SHA256SUMS" -O "$tmp/SHA256SUMS" 2>/dev/null || true
    else
        echo "install: need curl or wget (or use --binary)" >&2
        exit 1
    fi
    if [ -f "$tmp/SHA256SUMS" ] && command -v sha256sum >/dev/null 2>&1; then
        want=$(awk -v a="$asset" '$2 == a { print $1 }' "$tmp/SHA256SUMS")
        [ -z "$want" ] || echo "$want  $tmp/$asset" | sha256sum -c - >/dev/null || {
            echo "install: checksum mismatch for $asset" >&2
            exit 1
        }
    else
        echo "install: warning: checksum not verified (SHA256SUMS or sha256sum missing)" >&2
    fi
fi

mkdir -p "$INSTALL_DIR"
chmod 755 "$tmp/$asset"
mv -f "$tmp/$asset" "$INSTALL_DIR/clarkode"
echo "installed $INSTALL_DIR/clarkode ($arch-musl)"
case :$PATH: in
    *:"$INSTALL_DIR":*) ;;
    *) echo "add to PATH: export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
esac
