#!/usr/bin/env bash
set -eu

data_dir=$(mktemp -d)
trap 'rm -rf -- "$data_dir"' EXIT
"$1" --session-db-path "$data_dir/sessions"
