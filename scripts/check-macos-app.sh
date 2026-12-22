#!/usr/bin/env bash
# Usage: scripts/check-macos-app.sh <App.app> [--launch]
#
# Checks what only shows when a built bundle is started on a user's Mac:
# - every @rpath library has an LC_RPATH to be found through (0.11.1 and
#   earlier shipped a Swift @rpath load and no LC_RPATH, which dyld refuses
#   before main());
# - the binary's minimum macOS is the one Info.plist advertises.
# --launch also starts the app and requires it to stay up for 10 seconds.
set -euo pipefail

APP="${1:?usage: check-macos-app.sh <App.app> [--launch]}"
PLIST="$APP/Contents/Info.plist"
BIN="$APP/Contents/MacOS/$(plutil -extract CFBundleExecutable raw "$PLIST")"

commands=$(otool -l "$BIN")
rpath_loads=$(otool -L "$BIN" | awk '$1 ~ /^@rpath\// { print $1 }')
rpaths=$(awk '$2 == "LC_RPATH" { want = 1 } want && $1 == "path" { print $2; want = 0 }' <<<"$commands")
if [ -n "$rpath_loads" ] && [ -z "$rpaths" ]; then
  echo "::error::$BIN loads $rpath_loads but has no LC_RPATH: dyld will refuse to start it" >&2
  exit 1
fi

minos=$(awk '$1 == "minos" { print $2; exit }' <<<"$commands")
declared=$(plutil -extract LSMinimumSystemVersion raw "$PLIST")
# 12.0 and 12.0.0 are the same version
if [ "${minos%.0}" != "${declared%.0}" ]; then
  echo "::error::$BIN needs macOS $minos but Info.plist says $declared" >&2
  exit 1
fi
echo "$BIN: macOS $minos, @rpath loads: ${rpath_loads:-none}, LC_RPATH: ${rpaths:-none}"

if [ "${2:-}" = "--launch" ]; then
  "$BIN" &
  pid=$!
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    sleep 1
    if ! kill -0 "$pid" 2>/dev/null; then
      status=0
      wait "$pid" || status=$?
      echo "::error::$BIN exited with status $status right after launch" >&2
      exit 1
    fi
  done
  kill "$pid"
  wait "$pid" 2>/dev/null || true
  echo "$BIN starts and stays up"
fi
