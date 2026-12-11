# syntax=docker/dockerfile:1

ARG MCP_V8_VERSION=latest
ARG MCP_V8_REPO=r33drichards/mcp-js

FROM scratch AS release_assets

FROM debian:trixie-slim AS fetch

ARG MCP_V8_VERSION
ARG MCP_V8_REPO
ARG MCP_V8_USE_LOCAL_ASSETS=0
ARG TARGETARCH
ARG BUILDPLATFORM
ARG TARGETPLATFORM

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

RUN --mount=type=bind,from=release_assets,target=/release-assets set -eu; \
    case "${TARGETARCH:-$(dpkg --print-architecture)}" in \
      amd64) asset="mcp-v8-linux.gz" ;; \
      arm64) asset="mcp-v8-linux-arm64.gz" ;; \
      *) echo "mcp-v8 has no release binary for architecture '${TARGETARCH}'" >&2; exit 1 ;; \
    esac; \
    if [ "$MCP_V8_USE_LOCAL_ASSETS" = 1 ]; then \
      cp "/release-assets/$asset" /tmp/mcp-v8.gz; \
    else \
      case "$MCP_V8_VERSION" in \
        latest) url="https://github.com/${MCP_V8_REPO}/releases/latest/download/${asset}" ;; \
        v*)     url="https://github.com/${MCP_V8_REPO}/releases/download/${MCP_V8_VERSION}/${asset}" ;; \
        *)      url="https://github.com/${MCP_V8_REPO}/releases/download/v${MCP_V8_VERSION}/${asset}" ;; \
      esac; \
      echo "Downloading ${url}"; \
      curl --fail --silent --show-error --location --retry 5 --retry-delay 2 \
        -o /tmp/mcp-v8.gz "$url"; \
    fi; \
    gunzip -c /tmp/mcp-v8.gz > /mcp-v8; \
    chmod 0755 /mcp-v8; \
    rm /tmp/mcp-v8.gz; \
    if [ -z "${TARGETPLATFORM:-}" ] || [ "${BUILDPLATFORM:-}" = "${TARGETPLATFORM:-}" ]; then \
      /mcp-v8 --version; \
    fi

FROM debian:trixie-slim

LABEL io.modelcontextprotocol.server.name="io.github.r33drichards/mcp-js"

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -u 1000 mcpuser

COPY --from=fetch --chown=mcpuser:mcpuser /mcp-v8 /usr/local/bin/mcp-v8
COPY --chmod=0755 scripts/railway-entrypoint.sh /usr/local/bin/mcp-v8-entrypoint

RUN mkdir -p /data && chown mcpuser:mcpuser /data

USER mcpuser

EXPOSE 8080

ENV PORT=8080

ENV MCP_V8_ALLOWED_HOSTS=*

ENTRYPOINT ["mcp-v8-entrypoint"]

CMD []
