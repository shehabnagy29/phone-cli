#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PKG_DIR="$(cd "$HERE/../.." && pwd)"
OUT="${PHONE_CLI_MCPB_OUT:-$HERE/dist/phone-cli.mcpb}"
VERSION=""

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      VERSION="${2:-}"
      shift 2
      ;;
    --out)
      OUT="${2:-}"
      shift 2
      ;;
    *)
      echo "Usage: $0 [--version <x.y.z>] [--out <path.mcpb>]" >&2
      exit 2
      ;;
  esac
done

if [ -z "$VERSION" ]; then
  VERSION="$(sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$PKG_DIR/package.json" | head -n 1)"
fi
VERSION="${VERSION#v}"
if [ -z "$VERSION" ]; then
  echo "Could not determine phone-cli version from $PKG_DIR/package.json" >&2
  exit 1
fi

TAG="v$VERSION"
BASE_URL="${PHONE_CLI_RELEASE_BASE_URL:-https://github.com/lusor-ai/phone-cli/releases/download/$TAG}"
PLATFORMS=(
  "aarch64-apple-darwin:phone-darwin-arm64"
  "x86_64-apple-darwin:phone-darwin-x64"
  "x86_64-unknown-linux-gnu:phone-linux-x64"
)

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "sha256sum or shasum is required" >&2
    exit 1
  fi
}

for tool in curl tar zip; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "Missing required tool: $tool" >&2
    exit 1
  }
done

TMPDIR_BUILD="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_BUILD"' EXIT

STAGING="$TMPDIR_BUILD/stage"
mkdir -p "$STAGING/bin" "$STAGING/launcher" "$TMPDIR_BUILD/dl" "$TMPDIR_BUILD/extract"

curl -fsSL --retry 3 -o "$TMPDIR_BUILD/dl/SHA256SUMS.txt" "$BASE_URL/SHA256SUMS.txt"

for entry in "${PLATFORMS[@]}"; do
  triple="${entry%%:*}"
  name="${entry##*:}"
  archive="phone-cli-${TAG}-${triple}.tar.gz"
  curl -fsSL --retry 3 -o "$TMPDIR_BUILD/dl/$archive" "$BASE_URL/$archive"

  expected="$(awk -v file="$archive" '$2 == file {print $1}' "$TMPDIR_BUILD/dl/SHA256SUMS.txt" | head -n 1)"
  if [ -z "$expected" ]; then
    echo "Missing SHA-256 entry for $archive in SHA256SUMS.txt" >&2
    exit 1
  fi
  actual="$(sha256_file "$TMPDIR_BUILD/dl/$archive")"
  if [ "$actual" != "$expected" ]; then
    echo "SHA-256 mismatch for $archive: expected $expected, got $actual" >&2
    exit 1
  fi

  mkdir -p "$TMPDIR_BUILD/extract/$name"
  tar -xzf "$TMPDIR_BUILD/dl/$archive" -C "$TMPDIR_BUILD/extract/$name"
  if [ ! -f "$TMPDIR_BUILD/extract/$name/phone" ]; then
    echo "Archive $archive did not contain a phone binary" >&2
    exit 1
  fi
  cp "$TMPDIR_BUILD/extract/$name/phone" "$STAGING/bin/$name"
  chmod 755 "$STAGING/bin/$name"
done

sed -E "s/\"version\"[[:space:]]*:[[:space:]]*\"[^\"]*\"/\"version\": \"$VERSION\"/" \
  "$HERE/manifest.json" > "$STAGING/manifest.json"
cp "$HERE/launcher/index.js" "$STAGING/launcher/index.js"
cp "$HERE/../claude-directory/.claude-plugin/icon.png" "$STAGING/icon.png"
cp "$PKG_DIR/LICENSE" "$STAGING/LICENSE"
cp "$PKG_DIR/NOTICE" "$STAGING/NOTICE"

mkdir -p "$(dirname "$OUT")"
OUT_ABS="$(cd "$(dirname "$OUT")" && pwd)/$(basename "$OUT")"
rm -f "$OUT_ABS"
(
  cd "$STAGING"
  zip -q -r -X "$OUT_ABS" .
)

echo "Built $OUT_ABS"
echo "Version: $VERSION"
echo "SHA-256: $(sha256_file "$OUT_ABS")"
echo "Size: $(wc -c < "$OUT_ABS") bytes"
