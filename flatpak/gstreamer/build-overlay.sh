#!/usr/bin/env bash
set -euo pipefail

# Run inside flatpak build. Only the files selected by stage-overlay.sh ship.
sources="$1"
build_root="$2"
version="$3"
libass_version="$4"
export PKG_CONFIG_PATH="/app/lib/pkgconfig:/app/share/pkgconfig:${PKG_CONFIG_PATH:-}"
export LD_LIBRARY_PATH="/app/lib:${LD_LIBRARY_PATH:-}"
common=(--prefix=/app --libdir=lib --buildtype=debugoptimized --wrap-mode=nodownload)

build() {
  local module="$1" build_dir release="$version"
  if [[ "$module" == libass ]]; then release="$libass_version"; fi
  shift
  build_dir="$build_root/$module"
  printf 'Building %s\n' "$module"
  {
    meson setup "$build_dir" "$sources/$module-$release" "${common[@]}" "$@" &&
    ninja -C "$build_dir" -j "${SHOWTIME_NATIVE_JOBS:-10}" &&
    meson install -C "$build_dir" --no-rebuild
  } >"$build_root/$module.log" 2>&1 || {
    tail -60 "$build_root/$module.log" >&2
    return 1
  }
}

# Link libass into the one plugin that uses it. The Platform has no libass.
build libass -Ddefault_library=static -Dfontconfig=enabled -Dasm=enabled -Dtest=disabled -Dcompare=disabled \
  -Dprofile=disabled -Dfuzz=disabled -Dcheckasm=disabled
test "$(pkg-config --modversion libass)" = "$libass_version"
common+=(-Dtests=disabled -Ddoc=disabled)
build gstreamer -Dintrospection=disabled -Dexamples=disabled -Dbenchmarks=disabled -Dtools=enabled
test "$(pkg-config --modversion gstreamer-1.0)" = "$version"
build gst-plugins-base -Dintrospection=disabled -Dexamples=disabled -Dorc=enabled -Dgl=enabled
test "$(pkg-config --modversion gstreamer-video-1.0)" = "$version"
build gst-plugins-good -Dexamples=disabled -Dorc=enabled -Dpulse=enabled
build gst-plugins-bad -Dintrospection=disabled -Dexamples=disabled -Dorc=enabled \
  -Dwayland=enabled -Dva=enabled -Dvulkan=enabled -Dgpl=enabled -Dassrender=enabled
build gst-plugins-ugly -Dorc=enabled -Dgpl=enabled
build gst-libav '-Dc_args=["-DTRIPLET=\"x86_64-linux-gnu\""]'
