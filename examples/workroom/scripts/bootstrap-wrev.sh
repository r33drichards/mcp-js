#!/bin/sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
checkout="$root/vendor/wrev"
patch="$root/patches/wrev-desktop.patch"
revision=905ea6bb34220a799cfdcf3497de8e7b059d4562

if [ ! -d "$checkout" ]; then
    mkdir -p "$root/vendor"
    temporary=$(mktemp -d "$root/vendor/.wrev.XXXXXX")
    trap 'rm -rf "$temporary"' EXIT
    git -C "$temporary" init -q
    git -C "$temporary" remote add origin https://github.com/r33drichards/wrev.git
    git -C "$temporary" fetch -q --depth 1 origin "$revision"
    git -C "$temporary" checkout -q --detach FETCH_HEAD
    git -C "$temporary" apply "$patch"
    mv "$temporary" "$checkout"
fi

test "$(git -C "$checkout" rev-parse HEAD)" = "$revision" || {
    echo "vendor/wrev needs revision $revision. Move the existing checkout aside and run this script again." >&2
    exit 1
}
if git -C "$checkout" apply --reverse --check "$patch" 2>/dev/null; then
    exit 0
fi
git -C "$checkout" apply --check "$patch"
git -C "$checkout" apply "$patch"
