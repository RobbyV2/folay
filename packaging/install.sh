#!/usr/bin/env sh
set -eu

REPO="RobbyV2/folay"
INSTALL_DIR="${FOLAY_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)
    case "$ARCH" in
      x86_64|amd64) TARGET="x86_64-linux-musl" ;;
      aarch64|arm64) TARGET="aarch64-linux-musl" ;;
      *) echo "Unsupported Linux architecture: $ARCH" >&2; exit 1 ;;
    esac
    ;;
  Darwin)
    case "$ARCH" in
      arm64|aarch64) TARGET="aarch64-darwin" ;;
      x86_64) TARGET="x86_64-darwin" ;;
      *) echo "Unsupported macOS architecture: $ARCH" >&2; exit 1 ;;
    esac
    ;;
  *)
    echo "Unsupported OS: $OS (use install.ps1 on Windows)" >&2
    exit 1
    ;;
esac

TAG="${FOLAY_VERSION:-@VERSION@}"
if [ "${TAG#@}" != "$TAG" ]; then
  LATEST_URL="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")"
  TAG="${LATEST_URL##*/}"
fi
if [ -z "$TAG" ] || [ "$TAG" = "releases" ] || [ "$TAG" = "latest" ]; then
  echo "Failed to resolve latest release tag for $REPO" >&2
  exit 1
fi
VERSION="${TAG#v}"
ARCHIVE="folay-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/$REPO/releases/download/${TAG}"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

curl -fsSL "$BASE_URL/$ARCHIVE" -o "$TMP/$ARCHIVE"
curl -fsSL "$BASE_URL/SHA256SUMS.txt" -o "$TMP/SHA256SUMS.txt"

EXPECTED="$(awk -v f="$ARCHIVE" '$2 == f { print $1 }' "$TMP/SHA256SUMS.txt")"
if [ -z "$EXPECTED" ]; then
  echo "Checksum not found for $ARCHIVE" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "$TMP/$ARCHIVE" | awk '{ print $1 }')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "$TMP/$ARCHIVE" | awk '{ print $1 }')"
else
  echo "Neither sha256sum nor shasum found" >&2
  exit 1
fi

if [ "$EXPECTED" != "$ACTUAL" ]; then
  echo "Checksum mismatch for $ARCHIVE" >&2
  exit 1
fi

tar -xzf "$TMP/$ARCHIVE" -C "$TMP" folay LICENSE
if [ "$("$TMP/folay" --version)" != "folay $VERSION" ]; then
  echo "Cannot run folay $VERSION on this machine" >&2
  exit 1
fi
mkdir -p "$INSTALL_DIR"
case "$INSTALL_DIR" in
  */bin) LICENSE_DIR="${INSTALL_DIR%/bin}/share/licenses/folay" ;;
  *) LICENSE_DIR="$INSTALL_DIR" ;;
esac
mkdir -p "$LICENSE_DIR"
install -m 644 "$TMP/LICENSE" "$LICENSE_DIR/folay.LICENSE"
install -m 755 "$TMP/folay" "$INSTALL_DIR/folay"
echo "Installed folay $VERSION to $INSTALL_DIR/folay"
