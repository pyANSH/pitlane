#!/usr/bin/env bash
# Forge.app, a .dmg and a zipped .app from an already built macOS window binary. Run on a Mac (or a macOS runner);
# uses only tools macOS ships: codesign, hdiutil, ditto, plutil, xcrun (notarization only).
#
#   scripts/package-macos.sh --arch aarch64|x86_64 --bin <forge binary> --out <dir>
#
# Writes <out>/forge-<ver>-macos-<arch>.dmg and <out>/forge-<ver>-macos-<arch>-app.zip.
#
# Signing, chosen by environment variables (all optional):
#   MACOS_SIGN_IDENTITY   a "Developer ID Application: ..." identity in the keychain. Unset: ad-hoc signature ("-"),
#                         which lets the app run but gives Gatekeeper's "can't verify" warning on first open.
#   NOTARY_APPLE_ID, NOTARY_PASSWORD (an app-specific password), NOTARY_TEAM_ID
#                         with a Developer ID identity: submit the dmg to Apple, wait, and staple the ticket.
# So moving to a real certificate later changes secrets, not this script.
set -euo pipefail

die() { echo "package-macos: $*" >&2; exit 1; }

[ "$(uname -s)" = "Darwin" ] || die "this script runs on macOS only"

ARCH="" BIN="" OUT=""
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) ARCH="${2:-}"; shift 2 ;;
    --bin) BIN="${2:-}"; shift 2 ;;
    --out) OUT="${2:-}"; shift 2 ;;
    *) die "unknown argument $1" ;;
  esac
done
case "$ARCH" in aarch64|x86_64) ;; *) die "--arch must be aarch64 or x86_64" ;; esac
[ -f "$BIN" ] || die "--bin: no such file: $BIN"
[ -n "$OUT" ] || die "--out is required"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VER="$(sed -n 's/^version *= *"\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n1)"
[ -n "$VER" ] || die "no version in Cargo.toml"
ICNS="$ROOT/assets/icons/forge.icns"
for f in "$ICNS" "$ROOT/plugin/mcp.json" "$ROOT/plugin/hooks.json" "$ROOT/README.md"; do
  [ -f "$f" ] || die "missing $f in the repository"
done
for t in codesign hdiutil ditto plutil file; do
  command -v "$t" >/dev/null || die "$t not found (this must run on macOS)"
done

# The binary must be the architecture the file name will claim.
case "$ARCH" in aarch64) WANT=arm64 ;; x86_64) WANT=x86_64 ;; esac
file "$BIN" | grep -q "Mach-O" || die "$BIN is not a macOS binary"
file "$BIN" | grep -q "$WANT" || die "$BIN is not a $WANT binary: $(file "$BIN")"

mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

APP="$WORK/Forge.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/plugin"
cp "$BIN" "$APP/Contents/MacOS/forge"
chmod 755 "$APP/Contents/MacOS/forge"
cp "$ICNS" "$APP/Contents/Resources/forge.icns"
cp "$ROOT/plugin/mcp.json" "$ROOT/plugin/hooks.json" "$APP/Contents/Resources/plugin/"
{ awk '/^## Build/{exit} {print}' "$ROOT/README.md"; printf '\nThe full user guide is GUIDE.md next to this file.\n'; } > "$APP/Contents/Resources/README.md"
if [ -f "$ROOT/docs/GUIDE.md" ]; then cp "$ROOT/docs/GUIDE.md" "$APP/Contents/Resources/GUIDE.md"; fi

# 11.0 is the first macOS that runs on Apple silicon, and what the build targets (MACOSX_DEPLOYMENT_TARGET in CI).
cat > "$APP/Contents/Info.plist" <<P
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.forge.app</string>
  <key>CFBundleName</key><string>Forge</string>
  <key>CFBundleDisplayName</key><string>Forge</string>
  <key>CFBundleExecutable</key><string>forge</string>
  <key>CFBundleIconFile</key><string>forge</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleShortVersionString</key><string>$VER</string>
  <key>CFBundleVersion</key><string>$VER</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSPrincipalClass</key><string>NSApplication</string>
</dict>
</plist>
P
plutil -lint "$APP/Contents/Info.plist" >/dev/null || die "Info.plist is not valid"

IDENTITY="${MACOS_SIGN_IDENTITY:--}"
if [ "$IDENTITY" = "-" ]; then
  echo "signing ad hoc (no Developer ID: macOS will warn on first open)"
  codesign --sign - --force --deep "$APP"
else
  echo "signing with the Developer ID identity (hardened runtime)"
  codesign --sign "$IDENTITY" --force --deep --options runtime --timestamp "$APP"
fi
codesign --verify --deep --strict "$APP" || die "the signature on Forge.app does not verify"

DMG="$OUT/forge-$VER-macos-$ARCH.dmg"
ZIP="$OUT/forge-$VER-macos-$ARCH-app.zip"
rm -f "$DMG" "$ZIP"

STAGE="$WORK/dmg"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/Forge.app"
ln -s /Applications "$STAGE/Applications"
# hdiutil now and then answers "Resource busy" on a fresh runner: try again.
made=""
for _ in 1 2 3; do
  if hdiutil create -volname "Forge $VER" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null; then made=yes; break; fi
  sleep 5
done
[ -n "$made" ] || die "hdiutil could not make the dmg"
if [ "$IDENTITY" != "-" ]; then codesign --sign "$IDENTITY" --timestamp "$DMG"; fi

if [ "$IDENTITY" != "-" ] && [ -n "${NOTARY_APPLE_ID:-}" ] && [ -n "${NOTARY_PASSWORD:-}" ] && [ -n "${NOTARY_TEAM_ID:-}" ]; then
  echo "notarizing (this waits for Apple)"
  xcrun notarytool submit "$DMG" --apple-id "$NOTARY_APPLE_ID" --password "$NOTARY_PASSWORD" --team-id "$NOTARY_TEAM_ID" --wait || die "notarization failed"
  xcrun stapler staple "$DMG"
  xcrun stapler staple "$APP"
fi

# The zip holds the (stapled, when notarized) app itself, for people who prefer it to a disk image.
ditto -c -k --keepParent "$APP" "$ZIP"
[ -s "$DMG" ] && [ -s "$ZIP" ] || die "an output file is empty"
echo "wrote $DMG"
echo "wrote $ZIP"
