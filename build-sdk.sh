#!/usr/bin/env bash
# Build the player with host Cargo and the GNOME SDK with its Rust extension.
set -euo pipefail
cd "$(dirname "$0")"
source flatpak/gstreamer/runtime.env
if (( $# > 1 )) || [[ ${1:-build} != build ]]; then
  echo "Usage: $0 [build]" >&2
  exit 2
fi

# Resolve only locked dependencies before entering the offline SDK.
if [[ ${SHOWTIME_SDK_USE_VENDOR:-0} == 1 ]]; then
  test -d .cargo-vendor
else
  cargo vendor --locked .cargo-vendor >/dev/null
fi

flatpak run --unshare=network --nodevice=all --filesystem="$PWD":rw \
  --command=sh "org.gnome.Sdk//$runtime_branch" -c '
    set -eu
    cd "$1"
    export PATH="/usr/lib/sdk/rust-stable/bin:$PATH" CARGO_TARGET_DIR="$1/target/sdk"
    exec cargo build --release --offline --locked --no-default-features --bin showtime-rust
  ' sh "$PWD"
