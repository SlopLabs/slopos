#!/bin/sh
# Print what a kernel or a base built from this checkout is stamped with: the
# commit, then `-dirty` when a tracked file differs from it. Prints nothing
# where git or the history is missing, as in an unpacked archive.
#
# POSIX sh, run on the host and in the guest alike.
set -eu
cd "$(dirname "$0")/.."

commit="$(git rev-parse --short=12 HEAD 2>/dev/null)" || exit 0
changed="$(git status --porcelain --untracked-files=no 2>/dev/null)" || exit 0
echo "$commit${changed:+-dirty}"
