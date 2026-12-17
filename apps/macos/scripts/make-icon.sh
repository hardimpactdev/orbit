#!/usr/bin/env bash
# Renders the macOS app icon from Resources/OrbitIcon.icon into Resources/Orbit.icns.
# Rerun after OrbitIcon.icon changes.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="$ROOT/Resources/OrbitIcon.icon"
ICTOOL="${ICTOOL:-/Applications/Xcode.app/Contents/Applications/Icon Composer.app/Contents/Executables/ictool}"
WORK="$(mktemp -d)"
trap 'rm -r "$WORK"' EXIT
mkdir "$WORK/Orbit.iconset"
for size in 16 32 128 256 512; do
  for scale in 1 2; do
    name="icon_${size}x${size}"
    [[ "$scale" == "2" ]] && name="${name}@2x"
    "$ICTOOL" "$SRC" --export-image --output-file "$WORK/Orbit.iconset/$name.png" \
      --platform macOS --rendition Default --width "$size" --height "$size" --scale "$scale" >/dev/null
  done
done
iconutil -c icns "$WORK/Orbit.iconset" -o "$ROOT/Resources/Orbit.icns"
echo "$ROOT/Resources/Orbit.icns"
