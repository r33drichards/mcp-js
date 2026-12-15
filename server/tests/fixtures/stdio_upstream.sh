#!/usr/bin/env bash
set -eu

# Each guest worker opens its own upstream connection and needs its own sled store.
data_dir=$(mktemp -d)
trap 'rm -rf -- "$data_dir"' EXIT
"$1" --policies-json "$(python3 "$(dirname "$0")/e2e_policies.py" cli)" --session-db-path "$data_dir/sessions"
