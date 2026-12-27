#!/usr/bin/env bash
set -euo pipefail

crate_dir="$(cd "$(dirname "$0")" && pwd)"
# Build an x86_64 Flatpak with the patched GStreamer libraries.
# Use the GNOME Platform, SDK and Rust extension pinned in flatpak/gstreamer/runtime.env.
# Host tools: Flatpak, Git, Cargo, cargo-audit, Python 3.11+, curl, tar, sha256sum,
# desktop-file-validate, appstreamcli and glib-compile-schemas.
overlay_dir="$crate_dir/flatpak/gstreamer"
source "$overlay_dir/runtime.env"
if (( $# > 1 )) || [[ ${1:---patched-gstreamer} != --patched-gstreamer ]]; then
  echo "Usage: $0 [--patched-gstreamer]" >&2
  exit 2
fi

check_overlay_runtime() {
  local ref="$1" expected="$2" actual
  actual="$(flatpak info --user --show-commit "$ref")"
  if [[ "$actual" != "$expected" ]]; then
    printf 'Unexpected %s commit: %s (expected %s)\n' "$ref" "$actual" "$expected" >&2
    return 1
  fi
}

check_overlay_inputs() {
  check_overlay_runtime "org.gnome.Platform//$runtime_branch" "$platform_commit"
  check_overlay_runtime "org.gnome.Sdk//$runtime_branch" "$sdk_commit"
  check_overlay_runtime "org.freedesktop.Sdk.Extension.rust-stable//$rust_extension_branch" "$rust_extension_commit"
}

[[ "$(flatpak --default-arch)" == x86_64 ]] || {
  echo "The patched GStreamer recipe supports x86_64." >&2
  exit 2
}
check_overlay_inputs
python3 -I "$crate_dir/check-release-dependencies.py"
"$crate_dir/build-sdk.sh" build

work_dir="$(mktemp -d "$crate_dir/.flatpak-build-XXXXXX")"
app_dir="$work_dir/app"
repo_dir="$work_dir/repo"
bundle="$work_dir/io.github.filipboive.ChromaPattern.flatpak"

flatpak build-init \
  "$app_dir" io.github.filipboive.ChromaPattern org.gnome.Sdk org.gnome.Platform "$runtime_branch"

files="$app_dir/files"
install -Dm755 "$crate_dir/target/sdk/release/showtime-rust" "$files/bin/showtime-rust"
install -Dm644 "$crate_dir/data/io.github.filipboive.ChromaPattern.desktop" "$files/share/applications/io.github.filipboive.ChromaPattern.desktop"
install -Dm644 "$crate_dir/data/io.github.filipboive.ChromaPattern.service" "$files/share/dbus-1/services/io.github.filipboive.ChromaPattern.service"
install -Dm644 "$crate_dir/data/io.github.filipboive.ChromaPattern.gschema.xml" "$files/share/glib-2.0/schemas/io.github.filipboive.ChromaPattern.gschema.xml"
install -Dm644 "$crate_dir/data/io.github.filipboive.ChromaPattern.metainfo.xml" "$files/share/metainfo/io.github.filipboive.ChromaPattern.metainfo.xml"
desktop-file-validate "$files/share/applications/io.github.filipboive.ChromaPattern.desktop"
appstreamcli validate --no-net --override=url-homepage-missing=info "$files/share/metainfo/io.github.filipboive.ChromaPattern.metainfo.xml"
python3 -I "$crate_dir/tools/check-packaging-consistency.py" "$crate_dir"
glib-compile-schemas --strict "$files/share/glib-2.0/schemas"
bash "$crate_dir/tools/install-icons.sh" "$files/share"
bash "$overlay_dir/stage-overlay.sh" "$work_dir" "$files"
check_overlay_inputs

flatpak build-finish "$app_dir" \
  --command=showtime-rust \
  --share=ipc \
  --socket=fallback-x11 \
  --device=dri \
  --socket=wayland \
  --socket=pulseaudio \
  '--talk-name=org.gtk.vfs.*' \
  --filesystem=xdg-run/gvfsd

flatpak build-export "$repo_dir" "$app_dir" master
flatpak build-bundle --arch=x86_64 --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
  "$repo_dir" "$bundle" io.github.filipboive.ChromaPattern master
printf 'Staged app: %s\n' "$files"
printf 'Bundle created: %s\n' "$bundle"
