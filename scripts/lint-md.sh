#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Check the Markdown files, or correct them with --fix. Needs Node.js; npx
# downloads the pinned tools on first use.
set -euo pipefail
cd "$(dirname "$0")/.."

prettier=--check
markdownlint=()
case "${1-}" in
  "") ;;
  --fix) prettier=--write markdownlint=(--fix) ;;
  *) echo "Usage: $0 [--fix]" >&2; exit 2 ;;
esac

mapfile -t files < <(git ls-files --cached --others --exclude-standard '*.md')
((${#files[@]})) || { echo "No Markdown files found." >&2; exit 1; }
status=0
npx --yes markdownlint-cli2@0.24.2 --no-globs "${markdownlint[@]}" "${files[@]/#/:}" || status=1
npx --yes prettier@3.10.2 "$prettier" --log-level warn "${files[@]}" || status=1
((status == 0)) || [[ ${1-} == --fix ]] || echo "Most of this is corrected by: scripts/lint-md.sh --fix" >&2
exit "$status"
