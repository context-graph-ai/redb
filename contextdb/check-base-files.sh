#!/bin/sh
# Fails when a file of the redb release this fork is built on is missing from the tree.
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel) || exit 1
base=$(cat "$root/contextdb/base")
missing=$(git -C "$root" ls-tree -r --name-only "$base" | while IFS= read -r path; do
    [ -e "$root/$path" ] || [ -L "$root/$path" ] || printf '%s ' "$path"
done) || exit 1
if [ -n "$missing" ]; then
    echo "files of $base are missing: $missing"
    exit 1
fi
