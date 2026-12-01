#!/bin/sh
# Fails when a file that defines the bytes on disk differs from the hash recorded for it in
# layout-files.sha256, so a change to the file layout always shows as a changed line there.
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel) || exit 1
changed=$(cd "$root" && sha256sum --check --quiet contextdb/layout-files.sha256 2>&1 | sed -n 's/: FAILED.*//p' | tr '\n' ' ')
if [ -n "$changed" ]; then
    echo "files that define the bytes on disk changed: ${changed}record their new hashes in contextdb/layout-files.sha256 in the same change"
    exit 1
fi
