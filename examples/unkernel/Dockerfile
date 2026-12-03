# syntax=docker/dockerfile:1
FROM node:24-bookworm-slim AS build
WORKDIR /build
RUN --mount=type=secret,id=npm_ca \
    if [ -f /run/secrets/npm_ca ]; then export NODE_EXTRA_CA_CERTS=/run/secrets/npm_ca; fi; \
    npm install --no-save --no-package-lock --no-fund --no-audit \
      unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2 && \
    npm install --prefix /client --no-save --no-package-lock --no-fund --no-audit \
      --omit=dev @modelcontextprotocol/sdk@1.32.2
RUN ./node_modules/.bin/esbuild unkernel/web --bundle --platform=browser --format=esm \
      --minify --outfile=unkernel.mjs

FROM wholelottahoopla/mcp-js:0.23.2
LABEL org.opencontainers.image.source="https://github.com/r33drichards/mcp-js" \
      org.opencontainers.image.title="mcp-js with unkernel" \
      org.opencontainers.image.description="Standalone mcp-js image for running a Linux guest from JavaScript with the unkernel SDK."
USER root
WORKDIR /opt/unkernel
RUN install -d -m 0755 /etc/unkernel
COPY --from=build /usr/local/bin/node /usr/local/bin/node
COPY --from=build /usr/local/LICENSE /usr/share/doc/node/LICENSE
COPY --from=build /client/node_modules ./node_modules
COPY --from=build /build/unkernel.mjs /build/node_modules/unkernel/dist/unkernel.wasm ./
COPY --from=build /build/node_modules/unkernel/LICENSE /build/node_modules/unkernel/LICENSE-MIT /build/node_modules/unkernel/THIRD-PARTY.md /usr/share/doc/unkernel/
COPY --chmod=644 compose/client.mjs compose/serve-sdk.mjs ./
COPY --chmod=755 compose/run-js /usr/local/bin/run-js
COPY --chmod=644 compose/policies.json compose/modules.rego compose/filesystem.rego /etc/unkernel/

USER mcpuser
ENV MCP_V8_ALLOWED_HOSTS=localhost,127.0.0.1
HEALTHCHECK --interval=10s --timeout=4s --start-period=5s --retries=3 \
  CMD node -e "Promise.all(['http://127.0.0.1:8000/unkernel.mjs','http://127.0.0.1:8080/api/version'].map(url => fetch(url,{method:'HEAD'}))).then(rs => process.exit(rs.every(r => r.ok) ? 0 : 1)).catch(() => process.exit(1))"

ENTRYPOINT ["node", "/opt/unkernel/serve-sdk.mjs"]
CMD ["--http-port=8080", "--wasm-module=linux=/opt/unkernel/unkernel.wasm", "--heap-memory-max=192", "--heap-store=none", "--fs-store=dir", "--session-db-path=/data/sessions", "--allow-external-modules", "--policies-json=/etc/unkernel/policies.json"]
