#!/bin/sh
set -eu

npm install --prefix /assets --no-save --no-package-lock --no-fund --no-audit \
  unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2 @modelcontextprotocol/sdk@1.32.2
cp /src/linux.mjs /setup/client.mjs /assets/
./node_modules/.bin/esbuild linux.mjs --bundle --platform=browser --format=esm \
  --minify --outfile=unkernel.mjs
exec node /setup/serve-sdk.mjs
