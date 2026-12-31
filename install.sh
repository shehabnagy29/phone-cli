#!/bin/sh
set -eu

RAW_VERSION_OVERRIDE="${PHONE_CLI_VERSION:-}"
RAW_BASE_URL_OVERRIDE="${PHONE_CLI_BASE_URL:-}"
TRIMMED_VERSION_OVERRIDE=$(printf '%s' "$RAW_VERSION_OVERRIDE" | tr -d '[:space:]')
TRIMMED_BASE_URL_OVERRIDE=$(printf '%s' "$RAW_BASE_URL_OVERRIDE" | tr -d '[:space:]')
VERSION="${TRIMMED_VERSION_OVERRIDE:-0.7.5}"
INSTALL_DIR="${PHONE_CLI_INSTALL_DIR:-$HOME/.local/bin}"
BASE_URL="${TRIMMED_BASE_URL_OVERRIDE:-https://github.com/lusor-ai/phone-cli/releases/download}"
SOURCE_BUILD_CMD="git clone https://github.com/lusor-ai/phone-cli && cd phone-cli/crates && cargo build --release -p phone-cli"

die() {
  printf 'phone-cli installer: %s\n' "$*" >&2
  exit 1
}

detect_target() {
  os=$(uname -s)
  arch=$(uname -m)
  case "$os" in
    Darwin)
      case "$arch" in
        arm64|aarch64) printf 'aarch64-apple-darwin' ;;
        x86_64|amd64) printf 'x86_64-apple-darwin' ;;
        *) die "unsupported macOS architecture: $arch" ;;
      esac
      ;;
    Linux)
      case "$arch" in
        x86_64|amd64) printf 'x86_64-unknown-linux-gnu' ;;
        arm64|aarch64) printf 'aarch64-unknown-linux-gnu' ;;
        *) die "unsupported Linux architecture: $arch" ;;
      esac
      ;;
    *)
      die "unsupported operating system: $os (use npm i -g phone-cli on Windows)"
      ;;
  esac
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    die "sha256sum or shasum is required to verify downloads"
  fi
}

download() {
  url=$1
  dest=$2
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$dest" "$url"
  else
    die "curl or wget is required"
  fi
}

TARGET=$(detect_target)
case "$VERSION" in
  v*) TAG="$VERSION" ;;
  *) TAG="v$VERSION" ;;
esac

if [ "$TARGET" = "aarch64-unknown-linux-gnu" ] && [ -z "$TRIMMED_VERSION_OVERRIDE" ] && [ -z "$TRIMMED_BASE_URL_OVERRIDE" ]; then
  die "no prebuilt ${TAG} binary archive is published for ${TARGET}. Build from source with Rust: ${SOURCE_BUILD_CMD}"
fi

ARCHIVE="phone-cli-${TAG}-${TARGET}.tar.gz"
CLEAN_BASE=$(printf '%s' "$BASE_URL" | sed 's#/*$##')
ARCHIVE_URL="${CLEAN_BASE}/${TAG}/${ARCHIVE}"
CHECKSUMS_URL="${CLEAN_BASE}/${TAG}/SHA256SUMS.txt"

TMPDIR=$(mktemp -d)
DEX_TMP=""
cleanup() {
  rm -rf "$TMPDIR"
  if [ -n "$DEX_TMP" ]; then
    rm -f "$DEX_TMP"
  fi
}
trap cleanup EXIT INT TERM

printf 'Downloading %s...\n' "$ARCHIVE"
download "$ARCHIVE_URL" "$TMPDIR/$ARCHIVE"
download "$CHECKSUMS_URL" "$TMPDIR/SHA256SUMS.txt"

EXPECTED=$(awk -v f="$ARCHIVE" '$2 == f || $2 == ("*" f) { print tolower($1); exit }' "$TMPDIR/SHA256SUMS.txt")
[ -n "$EXPECTED" ] || die "SHA256SUMS.txt did not contain $ARCHIVE"

ACTUAL=$(sha256_file "$TMPDIR/$ARCHIVE" | tr '[:upper:]' '[:lower:]')
[ "$ACTUAL" = "$EXPECTED" ] || die "SHA-256 mismatch for $ARCHIVE (expected $EXPECTED, got $ACTUAL)"

tar --no-same-owner -xzf "$TMPDIR/$ARCHIVE" -C "$TMPDIR"
[ -f "$TMPDIR/phone" ] && [ ! -L "$TMPDIR/phone" ] || die "archive did not contain phone binary"

mkdir -p "$INSTALL_DIR"
cp "$TMPDIR/phone" "$INSTALL_DIR/phone"
chmod 755 "$INSTALL_DIR/phone"
cp "$TMPDIR/phone" "$INSTALL_DIR/phone-cli"
chmod 755 "$INSTALL_DIR/phone-cli"

if [ -d "$TMPDIR/android-engine" ] && [ ! -L "$TMPDIR/android-engine" ] \
  && [ -f "$TMPDIR/android-engine/classes.dex" ] && [ ! -L "$TMPDIR/android-engine/classes.dex" ]; then
  dex_dest_dir="$INSTALL_DIR/android-engine"
  [ ! -L "$dex_dest_dir" ] || die "refusing to install into symlink: $dex_dest_dir"
  mkdir -p "$dex_dest_dir"
  [ -d "$dex_dest_dir" ] && [ ! -L "$dex_dest_dir" ] || die "refusing to install into non-directory or symlink: $dex_dest_dir"
  chmod 755 "$dex_dest_dir"
  DEX_TMP=$(mktemp "$dex_dest_dir/.classes.dex.XXXXXX")
  cat "$TMPDIR/android-engine/classes.dex" > "$DEX_TMP"
  chmod 644 "$DEX_TMP"
  [ -d "$dex_dest_dir" ] && [ ! -L "$dex_dest_dir" ] || die "refusing to install into non-directory or symlink: $dex_dest_dir"
  mv -f "$DEX_TMP" "$dex_dest_dir/classes.dex"
  DEX_TMP=""
fi

printf 'Installed phone and phone-cli to %s\n' "$INSTALL_DIR"
case ":${PATH:-}:" in
  *":$INSTALL_DIR:"*) ;;
  *) printf 'Add %s to your PATH: export PATH="%s:$PATH"\n' "$INSTALL_DIR" "$INSTALL_DIR" ;;
esac
