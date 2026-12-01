#!/usr/bin/env bash
set -euo pipefail

version="${LIBHEIF_VERSION:-1.23.0}"
prefix="${LIBHEIF_PREFIX:-/usr/local}"
if pkg-config --atleast-version=1.21 libheif 2>/dev/null; then
  echo "libheif $(pkg-config --modversion libheif) is already available"
else
  build_dir="$(mktemp -d)"
  trap 'rm -rf "$build_dir"' EXIT
  archive="libheif-${version}.tar.gz"
  url="https://github.com/strukturag/libheif/releases/download/v${version}/${archive}"
  curl --fail --location --retry 3 --retry-delay 2 "$url" --output "$build_dir/$archive"
  tar -xzf "$build_dir/$archive" -C "$build_dir"
  cmake -S "$build_dir/libheif-${version}" -B "$build_dir/build" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="$prefix" \
    -DCMAKE_INSTALL_LIBDIR=lib \
    -DWITH_EXAMPLES=OFF \
    -DWITH_GDK_PIXBUF=OFF \
    -DBUILD_TESTING=OFF
  cmake --build "$build_dir/build" --parallel "$(nproc)"
  sudo cmake --install "$build_dir/build"
  sudo ldconfig
fi

export PKG_CONFIG_PATH="$prefix/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export LD_LIBRARY_PATH="$prefix/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
if [[ -n "${GITHUB_ENV:-}" ]]; then
  echo "PKG_CONFIG_PATH=$PKG_CONFIG_PATH" >>"$GITHUB_ENV"
  echo "LD_LIBRARY_PATH=$LD_LIBRARY_PATH" >>"$GITHUB_ENV"
fi
pkg-config --modversion libheif
