#!/usr/bin/env bash
set -euo pipefail

version="$1"
dir="$2"
checksum() {
  sha256sum "$dir/folay-$version-$1.tar.gz" | cut -d' ' -f1
}

sed \
  -e "s|@VERSION@|$version|g" \
  -e "s|@SHA256_DARWIN_ARM64@|$(checksum aarch64-darwin)|g" \
  -e "s|@SHA256_DARWIN_X64@|$(checksum x86_64-darwin)|g" \
  -e "s|@SHA256_LINUX_ARM64@|$(checksum aarch64-linux-gnu)|g" \
  -e "s|@SHA256_LINUX_X64@|$(checksum x86_64-linux-gnu)|g" \
  packaging/homebrew/folay.rb.tmpl > "$dir/folay.rb"
for script in install.sh install.ps1; do
  sed "s|@VERSION@|$version|g" "packaging/$script" > "$dir/$script"
done

cd "$dir"
assets=(
  folay-"$version"-{aarch64,x86_64}-{darwin,linux-gnu,linux-musl}.tar.gz
  folay-"$version"-{aarch64,x86_64}-windows.zip
  folay-"$version"-x86_64-windows-setup.exe
  folay_"$version"_{amd64,arm64}.deb
  folay-bin-"${version//-/_}"-1-x86_64.pkg.tar.zst
  PKGBUILD SRCINFO folay.rb install.sh install.ps1
)
for asset in "${assets[@]}"; do
  if [[ ! -s "$asset" ]]; then
    echo "Missing or empty release file: $asset" >&2
    exit 1
  fi
done
sha256sum "${assets[@]}" > SHA256SUMS.txt
files=(*)
if (( ${#files[@]} != ${#assets[@]} + 1 )); then
  echo "Unexpected file in the release directory" >&2
  exit 1
fi
