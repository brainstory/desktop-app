#!/usr/bin/env bash
# Build a Brainstory DMG without Finder automation (tauri's own dmg bundler
# needs AppleScript control of Finder, which fails in CI/SSH/headless shells).
# Usage: scripts/make-dmg.sh [product name]   (run after `pnpm tauri:build`)
# The product name defaults to Brainstory; the nightly build has its own.
set -euo pipefail

cd "$(dirname "$0")/.."

NAME="${1:-Brainstory}"
APP="src-tauri/target/release/bundle/macos/$NAME.app"
OUT_DIR="src-tauri/target/release/bundle/dmg"
VERSION=$(python3 -c "import json;print(json.load(open('src-tauri/tauri.conf.json'))['version'])")

[ -d "$APP" ] || { echo "$NAME.app not found - run 'pnpm tauri:build' first" >&2; exit 1; }
mkdir -p "$OUT_DIR"

STAGING=$(mktemp -d)
trap 'rm -rf "$STAGING"' EXIT
cp -R "$APP" "$STAGING/"
ln -sf /Applications "$STAGING/Applications"

# Seal the bundle with an ad-hoc signature when the build did not sign it
# (no signing identity is configured, and release builds pass --no-sign).
# Rust's linker only signs the bare executable: the bundle then has no
# _CodeSignature, nothing binds Info.plist or the resources, and on Apple
# Silicon a quarantined (downloaded) copy is reported as "damaged", a
# dialog with no "Open Anyway" route. An ad-hoc seal is still not a
# Developer ID signature - Gatekeeper keeps warning on first launch - but
# the bundle validates, so the warning is the one that can be overridden in
# System Settings. Only the staged copy is signed: the .app the updater
# archive was made from stays exactly as built.
STAGED_APP="$STAGING/$(basename "$APP")"
if [ ! -f "$STAGED_APP/Contents/_CodeSignature/CodeResources" ]; then
  codesign --force --deep --sign - "$STAGED_APP"
  codesign --verify --deep --strict "$STAGED_APP"
fi

OUT="$OUT_DIR/${NAME// /-}_${VERSION}_aarch64.dmg"
rm -f "$OUT"
hdiutil create -volname "$NAME" -srcfolder "$STAGING" -ov -format UDZO "$OUT"
echo "Created $OUT"
