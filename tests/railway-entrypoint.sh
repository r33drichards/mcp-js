#!/bin/sh
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
entrypoint=$repo_root/scripts/railway-entrypoint.sh
test_dir=$(mktemp -d)
trap 'rm -rf "$test_dir"' EXIT HUP INT TERM

cat > "$test_dir/mcp-v8" <<'EOF'
#!/bin/sh
printf 'mcp-v8 invoked: %s\n' "$*"
EOF
chmod +x "$test_dir/mcp-v8"

run_entrypoint() {
    env -i \
        PATH="$test_dir:/usr/bin:/bin" \
        RAILWAY_PROJECT_ID="${RAILWAY_PROJECT_ID:-}" \
        RAILWAY_PUBLIC_DOMAIN="${RAILWAY_PUBLIC_DOMAIN:-}" \
        JWKS_URL="${JWKS_URL:-}" \
        MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED="${MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED:-}" \
        sh "$entrypoint" --http-port 8080
}

RAILWAY_PROJECT_ID=
RAILWAY_PUBLIC_DOMAIN=
JWKS_URL=
MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED=
output=$(run_entrypoint)
[ "$output" = 'mcp-v8 invoked: --http-port 8080' ]

RAILWAY_PUBLIC_DOMAIN=mcp.example.com
JWKS_URL=https://issuer.example.com/jwks.json
MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED=
output=$(run_entrypoint)
[ "$output" = 'mcp-v8 invoked: --http-port 8080' ]

RAILWAY_PUBLIC_DOMAIN=mcp.example.com
JWKS_URL=
MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED=I_ACKNOWLEDGE_THIS_PUBLIC_SERVICE_RUNS_UNTRUSTED_CODE
output=$(run_entrypoint)
[ "$output" = 'mcp-v8 invoked: --http-port 8080' ]

RAILWAY_PUBLIC_DOMAIN=mcp.example.com
JWKS_URL=

assert_refused() {
    status=0
    output=$(run_entrypoint 2>&1) || status=$?
    if [ "$status" -eq 0 ]; then
        printf 'public unauthenticated startup unexpectedly succeeded\n' >&2
        exit 1
    fi
    [ "$status" -eq 78 ]
    case "$output" in
        *'Refusing to start an unauthenticated mcp-v8 service'*) ;;
        *) printf 'startup refusal did not explain the authentication requirement\n' >&2; exit 1 ;;
    esac
}

MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED=
assert_refused

MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED=wrong
assert_refused

# Railway services can gain a public route after their first startup.
RAILWAY_PROJECT_ID=example-project
RAILWAY_PUBLIC_DOMAIN=
MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED=
assert_refused

JWKS_URL=https://issuer.example.com/jwks.json
output=$(run_entrypoint)
[ "$output" = 'mcp-v8 invoked: --http-port 8080' ]
