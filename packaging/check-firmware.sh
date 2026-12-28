#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Fail when a directory tree holds one of Microsoft's receiver firmware files,
# by digest or by name (also compressed), or a Windows cabinet. CI runs it on every source archive and package.
#
#   packaging/check-firmware.sh DIR
set -euo pipefail

dir=${1:?Usage: $0 DIR}
digests=$(cd "$(dirname "$0")/.." && pwd)/crates/firmware/digests.txt
[[ -d $dir ]] || { echo "FAIL: no directory $dir" >&2; exit 1; }
hashes=$(awk '!/^#/ && NF { print $4 }' "$digests")
[[ -n $hashes ]] || { echo "FAIL: no digests in $digests" >&2; exit 1; }

list=$(mktemp)
trap 'rm -f "$list"' EXIT
find "$dir" -type f -exec sha256sum -- {} + >"$list"
[[ -s $list ]] || { echo "FAIL: $dir has no files" >&2; exit 1; }
if grep -F -- "$hashes" "$list" || sed 's|.*/||' "$list" | grep -iE '^(xone_dongle_|FW_ACC_)|\.cab$'; then
    echo "FAIL: Microsoft firmware in $dir" >&2; exit 1
fi
echo "ok: no receiver firmware in $(wc -l <"$list") files"
