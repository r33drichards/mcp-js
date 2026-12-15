#!/usr/bin/env bash
set -euo pipefail

REPO="r33drichards/mcp-js"
INSTALL_DIR="${MCP_V8_INSTALL_DIR:-/usr/local/bin}"
if [[ -n "${MCP_V8_INSTALL_DIR:-}" && ! -w "$INSTALL_DIR" ]]; then
  echo "MCP_V8_INSTALL_DIR must be an existing writable directory: $INSTALL_DIR" >&2
  exit 1
fi

# Match the server assets published by scripts/assemble-rust-release.sh.
OS=$(uname -s)
ARCH=$(uname -m)
case "$OS-$ARCH" in
  Linux-x86_64) BINARY_NAME="mcp-v8-linux" ;;
  Linux-aarch64 | Linux-arm64) BINARY_NAME="mcp-v8-linux-arm64" ;;
  Darwin-arm64) BINARY_NAME="mcp-v8-macos-arm64" ;;
  *)
    echo "Unsupported platform: $OS $ARCH" >&2
    exit 1
    ;;
esac

if [[ -n "${MCP_V8_VERSION:-}" ]]; then
  RELEASE="download/$MCP_V8_VERSION"
else
  RELEASE="latest/download"
fi
DOWNLOAD_URL="https://github.com/$REPO/releases/$RELEASE/$BINARY_NAME.gz"

# Avoid overwriting files in the directory where the installer was invoked.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "Downloading $DOWNLOAD_URL"
curl -fsSL "$DOWNLOAD_URL" -o "$tmp/mcp-v8.gz"
gunzip "$tmp/mcp-v8.gz"

TARGET="$INSTALL_DIR/mcp-v8"
if [[ -w "$INSTALL_DIR" ]]; then
  install -m 755 "$tmp/mcp-v8" "$TARGET"
else
  sudo install -m 755 "$tmp/mcp-v8" "$TARGET"
fi

echo "Installed mcp-v8 to $TARGET"
echo "You can now run: mcp-v8"
