#!/usr/bin/env bash
# Puts every artifact of a release into one folder, with the names Forge's updater and the README expect.
# Used by .github/workflows/release.yml; runs anywhere with bash, tar, zip and sha256sum (or shasum).
#
#   scripts/assemble-release.sh --in <artifacts> --out <dist>
#
# <artifacts> holds one folder per build job (what actions/download-artifact leaves):
#   linux-x86_64/{forge, forge_<v>_amd64.deb, forge-<v>-linux-x86_64.AppImage}   the app with its window
#   engine-linux-x86_64/forge                                                    engine only (no window)
#   linux-aarch64/{forge, *.deb, *.AppImage}                                     optional (no arm runner: skipped)
#   windows-x86_64/{forge.exe, forge-<v>-windows-x86_64-setup.exe}
#   macos-aarch64/*  macos-x86_64/*                                              dmg + zipped app, already named
# <dist> gets (3.2.4 as the example):
#   forge-3.2.4-linux-x86_64.tar.gz  forge-3.2.4-linux-aarch64.tar.gz  forge-3.2.4-windows-x86_64.zip
#   forge-linux-x86_64 (engine)  forge-linux-x86_64-window (the window binary alone: what the updater swaps in)
#   forge-3.2.4-windows-x86_64-setup.exe  the .deb, .AppImage, .dmg and -app.zip files
set -euo pipefail
die() { echo "assemble-release: $*" >&2; exit 1; }

IN="" OUT=""
while [ $# -gt 0 ]; do
  case "$1" in --in) IN="${2:-}"; shift 2 ;; --out) OUT="${2:-}"; shift 2 ;; *) die "unknown argument $1" ;; esac
done
[ -d "$IN" ] || die "--in: no such folder: $IN"
[ -n "$OUT" ] || die "--out is required"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IN="$(cd "$IN" && pwd)"
VER="$(sed -n 's/^version *= *"\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n1)"
[ -n "$VER" ] || die "no version in Cargo.toml"
mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"
[ -z "$(ls -A "$OUT")" ] || die "$OUT is not empty"

need() { [ -f "$1" ] || die "missing $1 (the build job that makes it failed or was skipped)"; }
STAGE="$(mktemp -d)"; trap 'rm -rf "$STAGE"' EXIT

# Windows zip and the Linux sidecar. Artifacts lose the executable bit; set it again.
need "$IN/engine-linux-x86_64/forge"
install -m 755 "$IN/engine-linux-x86_64/forge" "$OUT/forge-linux-x86_64"

for arch in x86_64 aarch64; do
  d="$IN/linux-$arch"
  if [ "$arch" = aarch64 ] && [ ! -d "$d" ]; then echo "assemble-release: no linux-aarch64 build in this release (no arm runner)"; continue; fi
  need "$d/forge"
  name="forge-$VER-linux-$arch"
  mkdir -p "$STAGE/$name"
  install -m 755 "$d/forge" "$STAGE/$name/forge"
  "$ROOT/scripts/stage-common.sh" "$STAGE/$name"
  tar -C "$STAGE" -czf "$OUT/$name.tar.gz" "$name"
  if [ "$arch" = x86_64 ]; then install -m 755 "$d/forge" "$OUT/forge-linux-x86_64-window"; fi
  need "$d/forge_${VER}_$([ "$arch" = x86_64 ] && echo amd64 || echo arm64).deb"
  need "$d/$name.AppImage"
  cp "$d"/*.deb "$d"/*.AppImage "$OUT/"
done

W="$IN/windows-x86_64"
need "$W/forge.exe"; need "$W/forge-$VER-windows-x86_64-setup.exe"
wname="forge-$VER-windows-x86_64"
mkdir -p "$STAGE/$wname"
cp "$W/forge.exe" "$STAGE/$wname/forge.exe"
install -m 755 "$IN/engine-linux-x86_64/forge" "$STAGE/$wname/forge-linux-x86_64"
"$ROOT/scripts/stage-common.sh" "$STAGE/$wname"
(cd "$STAGE" && zip -q -r -X "$OUT/$wname.zip" "$wname")
cp "$W/forge-$VER-windows-x86_64-setup.exe" "$OUT/"

for arch in aarch64 x86_64; do
  m="$IN/macos-$arch"
  need "$m/forge-$VER-macos-$arch.dmg"; need "$m/forge-$VER-macos-$arch-app.zip"
  cp "$m/forge-$VER-macos-$arch.dmg" "$m/forge-$VER-macos-$arch-app.zip" "$OUT/"
done
chmod 755 "$OUT"/*.AppImage 2>/dev/null || true
ls -l "$OUT"
