#!/usr/bin/env bash
# Linux packages from an already built window binary: a .deb and an AppImage.
#
#   scripts/package-linux.sh --arch x86_64|aarch64 --bin <forge window binary> --out <dir> [--only deb|appimage]
#
# Writes <out>/forge_<ver>_<amd64|arm64>.deb and <out>/forge-<ver>-linux-<arch>.AppImage.
# The AppImage needs appimagetool + the AppImage runtime: set APPIMAGETOOL and APPIMAGE_RUNTIME to local files, or let
# this script download the pinned releases (checked against the SHA-256 below) into $APPIMAGE_CACHE.
# Nothing here uses sudo, cargo or the network, except the optional download.
set -euo pipefail

die() { echo "package-linux: $*" >&2; exit 1; }

ARCH="" BIN="" OUT="" ONLY="all"
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) ARCH="${2:-}"; shift 2 ;;
    --bin) BIN="${2:-}"; shift 2 ;;
    --out) OUT="${2:-}"; shift 2 ;;
    --only) ONLY="${2:-}"; shift 2 ;;
    *) die "unknown argument $1" ;;
  esac
done
case "$ARCH" in x86_64) DEB_ARCH=amd64 ;; aarch64) DEB_ARCH=arm64 ;; *) die "--arch must be x86_64 or aarch64" ;; esac
[ -f "$BIN" ] || die "--bin: no such file: $BIN"
[ -n "$OUT" ] || die "--out is required"
case "$ONLY" in all|deb|appimage) ;; *) die "--only must be deb or appimage" ;; esac

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VER="$(sed -n 's/^version *= *"\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n1)"
[ -n "$VER" ] || die "no version in Cargo.toml"
for f in packaging/linux/forge.desktop packaging/linux/AppRun assets/icons/hicolor/256x256/forge.png assets/icons/hicolor/512x512/forge.png plugin/mcp.json plugin/hooks.json README.md; do
  [ -f "$ROOT/$f" ] || die "missing $f in the repository"
done
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# README without the maintainer sections, and the guide, as in package.sh.
readme() { { awk '/^## Build/{exit} {print}' "$ROOT/README.md"; printf '\nThe full user guide is GUIDE.md next to this file.\n'; } > "$1"; }

# Lays out /usr (also the AppDir's usr/) under $1.
layout() {
  local d="$1"
  install -d -m 755 "$d/usr/bin" "$d/usr/share/applications" "$d/usr/share/forge/plugin" "$d/usr/share/doc/forge"
  install -m 755 "$BIN" "$d/usr/bin/forge"
  install -m 644 "$ROOT/packaging/linux/forge.desktop" "$d/usr/share/applications/forge.desktop"
  install -m 644 "$ROOT/plugin/mcp.json" "$ROOT/plugin/hooks.json" "$d/usr/share/forge/plugin/"
  readme "$d/usr/share/doc/forge/README.md"; chmod 644 "$d/usr/share/doc/forge/README.md"
  if [ -f "$ROOT/docs/GUIDE.md" ]; then install -m 644 "$ROOT/docs/GUIDE.md" "$d/usr/share/doc/forge/GUIDE.md"; fi
  local s
  for s in "$ROOT"/assets/icons/hicolor/*x*/; do
    s="$(basename "$s")"
    install -d -m 755 "$d/usr/share/icons/hicolor/$s/apps"
    install -m 644 "$ROOT/assets/icons/hicolor/$s/forge.png" "$d/usr/share/icons/hicolor/$s/apps/forge.png"
  done
}

build_deb() {
  command -v dpkg-deb >/dev/null || die "dpkg-deb not found (apt install dpkg)"
  local d="$WORK/deb"
  layout "$d"
  # The binary needs a glibc as new as the newest symbol it uses; read it, don't guess.
  local glibc
  glibc="$(objdump -T "$BIN" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -n1 || true)"
  [ -n "$glibc" ] || glibc="2.31"
  # The window opens its display and graphics libraries at run time (they are not in `ldd`), so name them here:
  # X11 and Wayland, OpenGL/EGL, keyboard layouts.
  local deps="libc6 (>= $glibc), libgcc-s1, libgl1 | libegl1, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxi6, libxrender1, libwayland-client0, libwayland-egl1"
  install -d -m 755 "$d/usr/share/doc/forge"
  cat > "$d/usr/share/doc/forge/copyright" <<C
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: forge
Source: https://github.com/pyANSH/pitlane

Files: *
Copyright: The Pitlane authors
License: Apache-2.0
 On Debian systems, the full text of the Apache License, Version 2.0 can be found in
 /usr/share/common-licenses/Apache-2.0.
C
  chmod 644 "$d/usr/share/doc/forge/copyright"
  install -d -m 755 "$d/DEBIAN"
  local size
  size="$(du -sk "$d/usr" | cut -f1)"
  cat > "$d/DEBIAN/control" <<C
Package: forge
Version: $VER
Section: devel
Priority: optional
Architecture: $DEB_ARCH
Maintainer: Forge <noreply@forge.invalid>
Installed-Size: $size
Depends: $deps
Recommends: git
Homepage: https://github.com/pyANSH/pitlane
Description: One window for every project
 Forge runs, watches and connects your projects: dev servers, logs, databases,
 secrets and Claude Code, from one native window. The engine starts when you
 need it and stops when it is idle.
 .
 This package does not update itself: install the next .deb to upgrade.
C
  (cd "$d" && find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums)
  chmod 644 "$d/DEBIAN/control" "$d/DEBIAN/md5sums"
  dpkg-deb --root-owner-group -Zxz --build "$d" "$OUT/forge_${VER}_${DEB_ARCH}.deb" >/dev/null
  echo "wrote $OUT/forge_${VER}_${DEB_ARCH}.deb"
}

# Pinned, checked tools. Update these three lines together when moving to a newer appimagetool.
TOOL_VERSION="1.9.1"
RUNTIME_TAG="20251108"
tool_sha() { case "$1" in x86_64) echo ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 ;; aarch64) echo f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158 ;; esac; }
runtime_sha() { case "$1" in x86_64) echo 2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d ;; aarch64) echo 00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444 ;; esac; }

# fetch <url> <file> <sha256>: download once, refuse anything whose checksum differs.
fetch() {
  if [ ! -f "$2" ]; then
    command -v curl >/dev/null || die "curl not found"
    curl -fsSL --retry 3 -o "$2.part" "$1" || die "download failed: $1"
    mv "$2.part" "$2"
  fi
  echo "$3  $2" | sha256sum -c --status - || { rm -f "$2"; die "checksum mismatch for $1"; }
}

build_appimage() {
  local cache="${APPIMAGE_CACHE:-$WORK/tools}" tool="${APPIMAGETOOL:-}" runtime="${APPIMAGE_RUNTIME:-}"
  mkdir -p "$cache"
  if [ -z "$tool" ]; then
    tool="$cache/appimagetool-$ARCH.AppImage"
    fetch "https://github.com/AppImage/appimagetool/releases/download/$TOOL_VERSION/appimagetool-$ARCH.AppImage" "$tool" "$(tool_sha "$ARCH")"
  fi
  if [ -z "$runtime" ]; then
    runtime="$cache/runtime-$ARCH"
    fetch "https://github.com/AppImage/type2-runtime/releases/download/$RUNTIME_TAG/runtime-$ARCH" "$runtime" "$(runtime_sha "$ARCH")"
  fi
  [ -f "$tool" ] && [ -f "$runtime" ] || die "APPIMAGETOOL / APPIMAGE_RUNTIME point at missing files"
  chmod +x "$tool"
  local d="$WORK/Forge.AppDir"
  layout "$d"
  install -m 755 "$ROOT/packaging/linux/AppRun" "$d/AppRun"
  install -m 644 "$ROOT/packaging/linux/forge.desktop" "$d/forge.desktop"
  install -m 644 "$ROOT/assets/icons/hicolor/256x256/forge.png" "$d/forge.png"
  cp "$d/forge.png" "$d/.DirIcon"
  local out="$OUT/forge-$VER-linux-$ARCH.AppImage"
  # --appimage-extract-and-run: no FUSE needed on the build machine. ARCH tells the tool which runtime this is.
  ARCH="$ARCH" "$tool" --appimage-extract-and-run --runtime-file "$runtime" --no-appstream "$d" "$out" >"$WORK/appimagetool.log" 2>&1 || { cat "$WORK/appimagetool.log" >&2; die "appimagetool failed"; }
  chmod +x "$out"
  echo "wrote $out"
}

[ "$ONLY" = appimage ] || build_deb
[ "$ONLY" = deb ] || build_appimage
