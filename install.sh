#!/bin/sh
# Installs the latest brain release binary after checking its sha256
# Usage: curl -fsSL https://raw.githubusercontent.com/gabrielkoerich/brain/main/install.sh | sh
set -eu

REPO="gabrielkoerich/brain"
INSTALL_DIR="${BRAIN_INSTALL_DIR:-$HOME/.local/bin}"
BASE_URL="https://github.com/$REPO/releases/latest/download"

fail() {
    echo "brain install: $*" >&2
    exit 1
}

os=$(uname -s)
arch=$(uname -m)
if [ "$os" = Linux ]; then
    if command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | grep -qi musl; then
        fail "no musl binary, this release needs glibc, build from source: https://github.com/$REPO"
    fi
fi
case "$os/$arch" in
    Darwin/arm64)
        target="aarch64-apple-darwin"
        ;;
    Linux/x86_64)
        target="x86_64-unknown-linux-gnu"
        ;;
    Linux/aarch64)
        target="aarch64-unknown-linux-gnu"
        ;;
    *)
        fail "no release binary for $os $arch, build from source: https://github.com/$REPO"
        ;;
esac

# BRAIN_INSTALL_PRINT_TARGET=1 prints the target and stops, for tests
if [ "${BRAIN_INSTALL_PRINT_TARGET:-}" = 1 ]; then
    echo "$target"
    exit 0
fi

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
else
    fail "needs sha256sum or shasum to check the download"
fi

command -v curl >/dev/null 2>&1 || fail "needs curl"

asset="brain-$target"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

echo "Downloading $asset"
curl -fsSL -o "$tmp/$asset" "$BASE_URL/$asset"
curl -fsSL -o "$tmp/checksums.txt" "$BASE_URL/checksums.txt"

expected=$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1 }' "$tmp/checksums.txt")
[ -n "$expected" ] || fail "checksums.txt has no line for $asset"
actual=$(sha256 "$tmp/$asset")
[ "$expected" = "$actual" ] || fail "sha256 mismatch for $asset: expected $expected, got $actual"

mkdir -p "$INSTALL_DIR"
chmod 755 "$tmp/$asset"
mv "$tmp/$asset" "$INSTALL_DIR/brain"
echo "Installed $("$INSTALL_DIR/brain" --version) to $INSTALL_DIR/brain"

case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        echo "$INSTALL_DIR is not on your PATH. Add this line to your shell profile:"
        echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
        ;;
esac
