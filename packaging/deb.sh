#!/usr/bin/env bash
set -euo pipefail

VERSION="$1"
ARCH="$2"
BIN="$3"
OUT="$4"

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
chmod 755 "$STAGE"

install -Dm755 "$BIN" "$STAGE/usr/bin/folay"
install -Dm644 LICENSE "$STAGE/usr/share/doc/folay/copyright"
mkdir -p "$STAGE/DEBIAN"
GLIBC="$(readelf -W --version-info "$BIN" | grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -n1)"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: folay
Version: ${VERSION}
Section: devel
Priority: optional
Architecture: ${ARCH}
Depends: git (>= 1:2.27), libc6 (>= ${GLIBC#GLIBC_}), libgcc-s1
Suggests: acl
Maintainer: RobbyV2 <noreply@users.noreply.github.com>
Homepage: https://github.com/RobbyV2/folay
Description: Place files from other sources into a project without its git seeing them
 folay places files from git repositories, plain folders, and command providers
 into a project, hides them from the project's git, and sends edits back.
EOF

dpkg-deb --root-owner-group --build "$STAGE" "$OUT"
dpkg-deb --info "$OUT"
dpkg-deb --contents "$OUT"
