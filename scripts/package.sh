#!/usr/bin/env bash
# Builds the release artifacts into native/dist/, one build after another (memory-friendly):
#   forge-<ver>-linux-x86_64.tar.gz     the app with its window, plus plugin/ and the guide
#   forge-linux-x86_64                  engine only (the sidecar the Windows app installs into WSL)
#   forge-<ver>-windows-x86_64.zip      forge.exe + forge-linux-x86_64 (for "run in WSL") + plugin/ and the guide
# Windows is cross-built with cargo-zigbuild (zig path below, as in HANDOVER.md).
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
ZIG_DIR="${ZIG_DIR:-$HOME/.local/share/mise/installs/zig/0.14.1}"
VER=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
OUT="$PWD/dist"

# A signed release comes from a commit: refuse before the long builds, and again when signing (forge-release manifest).
if [ -n "$(git status --porcelain)" ]; then
  echo "package.sh: the working tree has uncommitted changes. Commit (or stash) first: a signed release must say which commit it is." >&2
  exit 1
fi
COMMIT=$(git rev-parse HEAD)
echo "Packaging commit $COMMIT"
rm -rf "$OUT" && mkdir -p "$OUT"

need_mem() {
  # Release builds with fat LTO want ~3 GB; wait rather than push WSL over the edge.
  for _ in $(seq 1 60); do
    avail=$(free -m | awk '/^Mem:/{print $7}')
    [ "$avail" -ge 3000 ] && return 0
    echo "waiting for memory (available ${avail} MB)"; sleep 20
  done
}

step() { echo; echo "== $*"; }

step "Signing key"
# The private key stays on this machine (~/.config/forge/update-ed25519.key); the public key goes into every build.
tool() { cargo run -q --no-default-features --features release-tool --target-dir target/tool --bin forge-release -- "$@"; }
# forge-release asks for the key's passphrase at the terminal (it never comes from an argument or the environment).
SIGNING_PUB=$(tool pubkey)
# The public keys a build trusts come from the repository (keys/, committed), never from a file in the config folder:
# the tree is clean (checked above), so these are what git has. The key file is only compared to them, so a swapped
# key fails here, before the long builds (docs/RELEASE-KEY.md).
hexkey() { tr -d '[:space:]' < "$1" | grep -E '^[0-9a-f]{64}$' || { echo "package.sh: $1 isn't a 64-digit public key" >&2; exit 1; }; }
[ -f keys/update-current.pub ] || { echo "package.sh: keys/update-current.pub is missing (commit the current public key there)" >&2; exit 1; }
COMMITTED=$(hexkey keys/update-current.pub)
if [ "$SIGNING_PUB" != "$COMMITTED" ]; then
  echo "package.sh: the signing key's public half is not the one committed in keys/update-current.pub." >&2
  echo "  Someone replaced ~/.config/forge/update-ed25519.key, or the key was rotated without committing its public key. Nothing is built." >&2
  exit 1
fi
FORGE_UPDATE_KEY="$COMMITTED"
export FORGE_UPDATE_KEY
# The keys change only by rotation (REVIEW-2 H6): keys/update-current.pub must be a key the earlier release on this
# machine trusts (the installed forge's compiled keys), and keys/update-next.pub counts only with its signature by the
# current key (keys/update-next.pub.sig, made by `forge-release accept-next` at a terminal). No passphrase needed here.
tool check-keys "$SIGNING_PUB" || { echo "package.sh: the committed release keys didn't pass (above). Nothing is built." >&2; exit 1; }
if [ -f keys/update-next.pub ]; then
  FORGE_UPDATE_KEY_NEXT=$(hexkey keys/update-next.pub)
  export FORGE_UPDATE_KEY_NEXT
else
  echo "No next key yet (forge-release next-key, then accept-next): this build can't be rescued by a different key if the signing key leaks."
fi

step "Linux app (window)"
need_mem; nice -n 15 cargo build --release
step "Linux engine only (WSL sidecar)"
need_mem; nice -n 15 cargo build --release --no-default-features --target-dir target/headless
step "Windows app"
need_mem
export CARGO_ZIGBUILD_ZIG_PATH="$ZIG_DIR/zig" PATH="$ZIG_DIR:$PATH"
nice -n 15 cargo zigbuild --release --target x86_64-pc-windows-gnu

step "Packing"
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
common() {
  mkdir -p "$1/plugin"
  cp plugin/mcp.json plugin/hooks.json "$1/plugin/"
  { awk '/^## Build/{exit} {print}' README.md; printf '\nThe full user guide is GUIDE.md next to this file.\n'; } > "$1/README.md"
  if [ -f docs/GUIDE.md ]; then cp docs/GUIDE.md "$1/GUIDE.md"; fi
}
L="$STAGE/forge-$VER-linux-x86_64"
common "$L"
cp target/release/forge "$L/forge"
tar -C "$STAGE" -czf "$OUT/forge-$VER-linux-x86_64.tar.gz" "forge-$VER-linux-x86_64"
cp target/headless/release/forge "$OUT/forge-linux-x86_64"
cp target/release/forge "$OUT/forge-linux-x86_64-window"
W="$STAGE/forge-$VER-windows-x86_64"
common "$W"
cp target/x86_64-pc-windows-gnu/release/forge.exe "$W/forge.exe"
cp target/headless/release/forge "$W/forge-linux-x86_64"
(cd "$STAGE" && python3 -c "import shutil,sys; shutil.make_archive(sys.argv[1], 'zip', '.', sys.argv[2])" "$OUT/forge-$VER-windows-x86_64" "forge-$VER-windows-x86_64")

step "Windows installer"
# Inno Setup on the Windows side (per-user: winget install JRSoftware.InnoSetup --scope user); WSL only.
if command -v cmd.exe >/dev/null 2>&1; then
  LOCAL=$(wslpath "$(cmd.exe /c 'echo %LOCALAPPDATA%' 2>/dev/null | tr -d '\r')")
  ISCC=""
  for c in "$LOCAL/Programs/Inno Setup 6/ISCC.exe" "/mnt/c/Program Files (x86)/Inno Setup 6/ISCC.exe" "/mnt/c/Program Files/Inno Setup 6/ISCC.exe"; do
    [ -f "$c" ] && ISCC="$c" && break
  done
  if [ -n "$ISCC" ]; then
    rm -rf "$OUT/stage-windows" && cp -r "$W" "$OUT/stage-windows"
    "$ISCC" /Q "/DAppVersion=$VER" "/DSrc=$(wslpath -w "$OUT/stage-windows")" "/DOutDir=$(wslpath -w "$OUT")" "$(wslpath -w packaging/windows/forge.iss)"
    rm -rf "$OUT/stage-windows"
  else
    echo "Inno Setup not found: skipping the installer (winget install JRSoftware.InnoSetup --scope user)"
  fi
fi

step "Signing the release"
tool manifest "$OUT" "$VER"

step "Artifacts"
(cd "$OUT" && ls -la && sha256sum -- *.* forge-linux-x86_64 forge-linux-x86_64-window | tee SHA256SUMS)

echo
echo "Try it here first. To install it with the self-updater: forge update add $OUT"
