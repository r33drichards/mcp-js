#!/bin/sh
set -eu

anonymous_acknowledgement=I_ACKNOWLEDGE_THIS_PUBLIC_SERVICE_RUNS_UNTRUSTED_CODE

if { [ -n "${RAILWAY_PROJECT_ID:-}" ] || [ -n "${RAILWAY_PUBLIC_DOMAIN:-}" ]; } \
    && [ -z "${JWKS_URL:-}" ] \
    && [ "${MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED:-}" != "$anonymous_acknowledgement" ]; then
    printf '%s\n' \
        'Refusing to start an unauthenticated mcp-v8 service on Railway.' \
        'Set JWKS_URL to the HTTPS signing-key endpoint for your OIDC issuer.' \
        'For an intentional disposable experiment, set MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED=' \
        "$anonymous_acknowledgement" >&2
    exit 78
fi

exec mcp-v8 "$@"
