#!/usr/bin/env bash
set -euo pipefail

version="$1"
dir="$2"
checksum() {
  sha256sum "$dir/folay-$version-$1-linux-gnu.tar.gz" | cut -d' ' -f1
}
x64="$(checksum x86_64)"
arm64="$(checksum aarch64)"
sed \
  -e "s|@VERSION@|$version|g" \
  -e "s|@PKGVER@|${version//-/_}|g" \
  -e "s|@SHA256_LINUX_X64@|$x64|g" \
  -e "s|@SHA256_LINUX_ARM64@|$arm64|g" \
  packaging/aur/folay-bin/PKGBUILD.tmpl > "$dir/PKGBUILD"
