# syntax=docker/dockerfile:1
FROM scratch AS v8-amd64
ADD --checksum=sha256:b6683e9afcb77fbd8cb2c3acf45d34d52029ab216b332522c95179c12f0fed3c https://github.com/denoland/rusty_v8/releases/download/v152.2.0/librusty_v8_release_x86_64-unknown-linux-gnu.a.gz /v8.a.gz
FROM scratch AS v8-arm64
ADD --checksum=sha256:c40196bbf182532e583f65b7daf0196fdbb3354e6fac59b31d0539c20f931f3d https://github.com/denoland/rusty_v8/releases/download/v152.2.0/librusty_v8_release_aarch64-unknown-linux-gnu.a.gz /v8.a.gz
FROM v8-${TARGETARCH} AS v8-archive

FROM rust:1.100.1-trixie AS server-build
RUN apt-get update && apt-get install -y --no-install-recommends clang libclang-dev lld cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
ADD https://github.com/r33drichards/mcp-js.git#200ca608a6e3f096b746e119dcb4b2cbc380dd72 /src
COPY --from=v8-archive /v8.a.gz /tmp/v8.a.gz
RUN gzip -d /tmp/v8.a.gz
# Keep all three CLI downloads provided by the base server.
ADD --checksum=sha256:715ebb7dce1d2e61429ea57d93291bfe75cc4e474c14532da511484eafb67837 https://github.com/r33drichards/mcp-js/releases/download/v0.23.2/mcp-v8-cli-linux-x86_64 /cli/linux-x86_64
ADD --checksum=sha256:bb80157c659630093c95cd9925747a809e8c2d85f2051db6ebe96f2c954ff166 https://github.com/r33drichards/mcp-js/releases/download/v0.23.2/mcp-v8-cli-linux-arm64 /cli/linux-arm64
ADD --checksum=sha256:364c08d264445585d7f392047fe863fdd2e74320dc2010423dfc2d91558da414 https://github.com/r33drichards/mcp-js/releases/download/v0.23.2/mcp-v8-cli-macos-arm64 /cli/macos-arm64
ENV RUSTY_V8_ARCHIVE=/tmp/v8.a \
    MCP_V8_CLI_LINUX_X86_64=/cli/linux-x86_64 \
    MCP_V8_CLI_LINUX_AARCH64=/cli/linux-arm64 \
    MCP_V8_CLI_MACOS_AARCH64=/cli/macos-arm64 \
    RUSTFLAGS="-C link-arg=-fuse-ld=lld" \
    RELEASE_VERSION=0.1.0+git.200ca608
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release --jobs=2 -p server \
    && install -s target/release/server /usr/local/bin/mcp-v8

FROM node:24-bookworm-slim AS build
WORKDIR /build
RUN --mount=type=secret,id=npm_ca \
    if [ -f /run/secrets/npm_ca ]; then export NODE_EXTRA_CA_CERTS=/run/secrets/npm_ca; fi; \
    npm install --no-save --no-package-lock --no-fund --no-audit \
      unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2 && \
    npm install --prefix /client --no-save --no-package-lock --no-fund --no-audit \
      --omit=dev @modelcontextprotocol/sdk@1.32.2 && \
    npm install --prefix /wisp --no-save --no-package-lock --no-fund --no-audit \
      --omit=dev @mercuryworkshop/wisp-js@0.5.4
ADD --checksum=sha256:2826402c876e22d1ac0fa07d9324eb66273234aaaf8e81b8b8521db517e3c395 https://github.com/pithings/unkernel/releases/download/v0.3.0-261202-b033dc7/alpine.erofs /build/alpine.erofs
COPY init.mjs .
RUN ./node_modules/.bin/esbuild init.mjs --bundle --platform=browser --format=iife --loader:.erofs=binary \
      '--define:import.meta.url="file:///opt/unkernel/init.js"' --minify --outfile=init.js

FROM wholelottahoopla/mcp-js:0.23.2
LABEL org.opencontainers.image.source="https://github.com/r33drichards/mcp-js" \
      org.opencontainers.image.title="mcp-js with unkernel" \
      org.opencontainers.image.description="Standalone mcp-js image for running a Linux guest from JavaScript with the unkernel SDK." \
      io.mcp-js.server-revision="200ca608a6e3f096b746e119dcb4b2cbc380dd72"
USER root
WORKDIR /opt/unkernel
RUN install -d -m 0755 /etc/unkernel
COPY --from=server-build /usr/local/bin/mcp-v8 /usr/local/bin/mcp-v8
COPY --from=build /usr/local/bin/node /usr/local/bin/node
COPY --from=build /usr/local/LICENSE /usr/share/doc/node/LICENSE
COPY --from=build /client/node_modules ./node_modules
COPY --from=build /wisp/node_modules /opt/wisp/node_modules
COPY --from=build /build/init.js /build/node_modules/unkernel/dist/unkernel.wasm ./
COPY --from=build /build/node_modules/unkernel/LICENSE /build/node_modules/unkernel/LICENSE-MIT /build/node_modules/unkernel/THIRD-PARTY.md /usr/share/doc/unkernel/
COPY --chmod=644 compose/client.mjs call.mjs ./
COPY --chmod=755 compose/run-js /usr/local/bin/run-js
COPY --chmod=644 compose/policies.json compose/filesystem.rego compose/websocket.rego /etc/unkernel/

USER mcpuser
ENV PORT="" MCP_V8_ALLOWED_HOSTS=localhost,127.0.0.1
HEALTHCHECK --interval=10s --timeout=4s --start-period=5s --retries=3 \
  CMD node -e "fetch('http://127.0.0.1:8080/api/version',{method:'HEAD'}).then(r => process.exit(r.ok ? 0 : 1)).catch(() => process.exit(1))"

ENTRYPOINT ["mcp-v8"]
CMD ["--http-port=8080", "--wasm-module=linux=/opt/unkernel/unkernel.wasm", "--init-script=@/opt/unkernel/init.js", "--heap-memory-max=192", "--heap-store=none", "--fs-store=dir", "--session-db-path=/data/sessions", "--policies-json=/etc/unkernel/policies.json"]
