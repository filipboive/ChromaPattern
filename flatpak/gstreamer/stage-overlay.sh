#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
source "$here/runtime.env"
work_dir="$1"
stage="$2"
version=1.28.10
libass_version=0.17.5
modules=(gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugins-ugly gst-libav)
sources="$work_dir/gstreamer-sources"
build="$work_dir/gstreamer-build"
native_app="$work_dir/gstreamer-app"

mkdir -p "$sources" "$build"
packages=()
fetch() {
  local archive="$1.tar.xz" url="$2"
  packages+=("$1")
  if [[ -n "${SHOWTIME_GSTREAMER_SOURCE_DIR:-}" ]]; then
    cp -- "$SHOWTIME_GSTREAMER_SOURCE_DIR/$archive" "$sources/$archive"
  else
    curl --fail --location --proto '=https' --retry 2 --silent --show-error \
      --output "$sources/$archive" "$url/$archive"
  fi
}
fetch "libass-$libass_version" "https://github.com/libass/libass/releases/download/$libass_version"
for module in "${modules[@]}"; do
  fetch "$module-$version" "https://gstreamer.freedesktop.org/src/$module"
done
(
  cd "$sources"
  sha256sum --check "$here/sources.sha256"
  for package in "${packages[@]}"; do
    tar -xf "$package.tar.xz"
  done
)
apply_patch() {
  # Treat each archive as a standalone tree. Git can skip archive-relative
  # patch paths if it discovers the enclosing Showtime checkout.
  GIT_CEILING_DIRECTORIES="$sources" git -C "$sources/$1-$version" apply --verbose -p3 "$here/$2"
}
apply_patch gstreamer gst-1.28.10-basesink-step.patch
apply_patch gst-plugins-base gst-1.28-source-ownership.patch
apply_patch gst-plugins-base gst-1.28.10-eos-preroll.patch
apply_patch gst-plugins-base gst-1.28.10-subtitle-source-order.patch
apply_patch gst-plugins-base gst-1.28.10-playback-stop-races.patch
apply_patch gst-plugins-base gst-1.28.10-playsink-late-pad.patch
apply_patch gst-plugins-base gst-1.28.10-video-renegotiation.patch
apply_patch gst-plugins-good gst-1.28.10-matroska-video-cluster.patch
apply_patch gst-plugins-good gst-1.28.10-matroska-early-cues.patch
apply_patch gst-plugins-good gst-1.28.10-matroska-early-subtitles.patch
apply_patch gst-plugins-good gst-1.28.10-matroska-text-bounds.patch
apply_patch gst-plugins-good gst-1.28.10-scaletempo-reset.patch
apply_patch gst-plugins-good gst-1.28.10-qtdemux-open-gop.patch
apply_patch gst-plugins-good gst-1.28.10-qtdemux-chapters.patch
apply_patch gst-plugins-good gst-1.28.10-avi-duration.patch
apply_patch gst-plugins-bad gst-1.28.10-hevc-flush.patch
apply_patch gst-plugins-bad gst-1.28.10-va-hevc-allocation.patch
apply_patch gst-plugins-bad gst-1.28.10-play-stream-leak.patch
apply_patch gst-plugins-bad gst-1.28.10-pgs-objects.patch
apply_patch gst-libav gst-1.28.9-libav-codec-registry.patch

flatpak build-init "$native_app" io.github.filipboive.ChromaPattern org.gnome.Sdk org.gnome.Platform "$runtime_branch"
flatpak build --filesystem="$work_dir":rw --filesystem="$here":ro \
  --env="SHOWTIME_NATIVE_JOBS=${SHOWTIME_NATIVE_JOBS:-10}" \
  "$native_app" bash "$here/build-overlay.sh" "$sources" "$build" "$version" "$libass_version"

native="$native_app/files"
platform="$(flatpak info --user --show-location "org.gnome.Platform//$runtime_branch")/files"
mkdir -p "$stage"/{bin,lib/gstreamer-1.0,libexec/gstreamer-1.0}
cp -a "$native"/lib/libgst*.so* "$stage/lib/"
cp -a "$native"/lib/gstreamer-1.0/libgst*.so "$stage/lib/gstreamer-1.0/"
test -f "$stage/lib/gstreamer-1.0/libgstassrender.so"
cp -a "$native/libexec/gstreamer-1.0/gst-plugin-scanner" "$stage/libexec/gstreamer-1.0/"
cp -a "$native/bin/gst-inspect-1.0" "$native/bin/gst-launch-1.0" "$stage/bin/"
cp -a "$platform"/lib/x86_64-linux-gnu/gstreamer-1.0/libgst{gtk4,dav1d,gif,hlssink3,nice,pipewire,rsrtp,spotify}.so \
  "$stage/lib/gstreamer-1.0/"

for package in "${packages[@]}"; do
  license_dir="$stage/share/licenses/$package"
  mkdir -p "$license_dir"
  find "$sources/$package" -maxdepth 1 -type f \( -iname 'copying*' -o -iname 'license*' \) \
    -exec cp '{}' "$license_dir/" \;
done

mv "$stage/bin/showtime-rust" "$stage/libexec/showtime-rust"
cat >"$stage/libexec/showtime-gstreamer-env" <<'ENV'
export GST_PLUGIN_SYSTEM_PATH_1_0=/app/lib/gstreamer-1.0
export GST_PLUGIN_SCANNER=/app/libexec/gstreamer-1.0/gst-plugin-scanner
unset GST_PLUGIN_PATH GST_PLUGIN_PATH_1_0
ENV
cat >"$stage/bin/showtime-rust" <<'WRAPPER'
#!/bin/sh
set -eu
. /app/libexec/showtime-gstreamer-env
exec /app/libexec/showtime-rust "$@"
WRAPPER
chmod 0755 "$stage/bin/showtime-rust"
