#!/usr/bin/env bash
set -euo pipefail

src=$1
dst=$2
from=$3
to=$4

# The paths have equal lengths so substitution preserves file sizes and
# offsets in binaries. A dot in a package name or version is literal.
export LC_ALL=C
rewrite="s%${from//./[.]}%$to%g"

# GNU tar can represent files of 4 GiB or more. Transform names and link
# targets before tar computes header checksums, then rewrite file contents.
# Sparse encoding would let sed match across a hole in the original file.
unset TAR_OPTIONS
mkdir -p "$dst"
tar --format=gnu --transform="$rewrite" -C "$src" -cf - . |
    sed --binary "$rewrite" |
    tar -C "$dst" -xpf -
chmod -R u+w "$dst"
