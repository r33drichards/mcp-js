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

# The server refuses to start without an explicit service policy. The image
# bakes a packaged default at /etc/mcp-v8/policies.json (the loopback/stdio
# development profile plus a wildcard-listener grant; see
# policies/docker-listener.rego). Use it only when the operator supplied no
# policy of their own -- an explicit --policies-json, MCP_V8_POLICIES_JSON,
# or --config always wins. Mounting over /etc/mcp-v8/policies.json replaces
# the default without changing arguments.
if [ -z "${MCP_V8_POLICIES_JSON:-}" ]; then
    has_policy_arg=0
    for arg in "$@"; do
        case "$arg" in
            --policies-json|--policies-json=*|--config|--config=*)
                has_policy_arg=1
                break
                ;;
        esac
    done
    if [ "$has_policy_arg" -eq 0 ]; then
        set -- "$@" --policies-json /etc/mcp-v8/policies.json
    fi
fi

exec mcp-v8 "$@"
