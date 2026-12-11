#!/usr/bin/env bash
set -eu

# Each guest worker opens its own upstream connection and needs its own sled store.
data_dir=$(mktemp -d)
trap 'rm -rf -- "$data_dir"' EXIT
"$1" --session-db-path "$data_dir/sessions"
