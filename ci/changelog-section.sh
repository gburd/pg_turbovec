#!/usr/bin/env bash
# ci/changelog-section.sh VERSION: print that version's section of CHANGELOG.md.
#
# Headings look like "## [2.13.0] — 2026-10-15".  Prints from the heading whose
# version is exactly VERSION up to the next "## " heading.
set -euo pipefail
awk -v ver="${1#v}" '
  /^## / {
    if (inblk) exit
    h = $0; sub(/^## +\[?v?/, "", h); sub(/[^0-9A-Za-z.+-].*$/, "", h)
    if (h == ver) inblk = 1
  }
  inblk { print }
' "$(dirname "$0")/../CHANGELOG.md"
