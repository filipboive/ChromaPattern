#!/usr/bin/env bash
# Install the app icon and its one-colour version.
# Usage: bash tools/install-icons.sh SHARE_DIRECTORY...
set -euo pipefail

: "${1:?Usage: bash tools/install-icons.sh SHARE_DIRECTORY...}"
assets="$(cd "$(dirname "$0")/../assets" && pwd)"
app_id=io.github.filipboive.ChromaPattern
for share in "$@"; do
  install -Dm644 "$assets/$app_id.svg" "$share/icons/hicolor/scalable/apps/$app_id.svg"
  install -Dm644 "$assets/$app_id-symbolic.svg" "$share/icons/hicolor/symbolic/apps/$app_id-symbolic.svg"
done
