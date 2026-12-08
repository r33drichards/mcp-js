#!/bin/sh
# Fetch a pinned, checksum-verified MCP-JS release for this platform.
set -eu
version=v0.23.2
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) asset=mcp-v8-linux.gz; digest=8e126f7275832fd857a8ac9ac99cc7e2220045b8a347faa07a19ad213fb14c8a ;;
  Linux-aarch64|Linux-arm64) asset=mcp-v8-linux-arm64.gz; digest=4b8271110f5ae4f745560423fcdf8abaf8df62c4466dd23547ec1d4ec0875f78 ;;
  Darwin-arm64) asset=mcp-v8-macos-arm64.gz; digest=275ca57e42742edf641349827777d186b17a87496f57b4af48355fa2519c56ee ;;
  *) echo "MCP-JS $version has no prebuilt server for $(uname -sm)." >&2; exit 1 ;;
esac
dest=${1:-"$(dirname "$0")/../bin"}
mkdir -p "$dest"
stage=$(mktemp -d "$dest/.mcp-install-XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
curl -fLsS --retry 2 "https://github.com/r33drichards/mcp-js/releases/download/$version/$asset" -o "$stage/archive.gz"
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$stage/archive.gz" | cut -d' ' -f1)
else
  actual=$(shasum -a 256 "$stage/archive.gz" | cut -d' ' -f1)
fi
[ "$actual" = "$digest" ] || { echo "MCP-JS download checksum mismatch" >&2; exit 1; }
gzip -dc "$stage/archive.gz" > "$stage/mcp-v8"
chmod 755 "$stage/mcp-v8"
mv "$stage/mcp-v8" "$dest/mcp-v8"
echo "Installed $dest/mcp-v8"
