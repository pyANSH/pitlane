#!/usr/bin/env bash
# Copies what ships beside every binary (plugin files, README without the maintainer sections, the guide) into <dir>.
#   scripts/stage-common.sh <dir>
set -euo pipefail
[ $# -eq 1 ] || { echo "usage: stage-common.sh <dir>" >&2; exit 1; }
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
for f in plugin/mcp.json plugin/hooks.json README.md; do
  [ -f "$ROOT/$f" ] || { echo "stage-common: missing $f" >&2; exit 1; }
done
mkdir -p "$1/plugin"
cp "$ROOT/plugin/mcp.json" "$ROOT/plugin/hooks.json" "$1/plugin/"
{ awk '/^## Build/{exit} {print}' "$ROOT/README.md"; printf '\nThe full user guide is GUIDE.md next to this file.\n'; } > "$1/README.md"
if [ -f "$ROOT/docs/GUIDE.md" ]; then cp "$ROOT/docs/GUIDE.md" "$1/GUIDE.md"; fi
