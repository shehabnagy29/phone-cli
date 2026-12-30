#!/bin/sh
set -eu

VERSION="${BLOOD_PHONE_VERSION:-latest}"
INSTALL_DIR="${BLOOD_PHONE_INSTALL_DIR:-$HOME/.local/bin}"
BASE_URL="${BLOOD_PHONE_BASE_URL:-https://github.com/lusor-ai/blood-phone/releases}"

HELPER_VERSION_RAW="${PHONE_CLI_HELPER_VERSION:-}"
HELPER_BASE_RAW="${PHONE_CLI_HELPER_BASE_URL:-}"
HELPER_VERSION="${HELPER_VERSION_RAW:-0.7.0}"
HELPER_BASE_URL="${HELPER_BASE_RAW:-https://github.com/lusor-ai/phone-cli/releases}"
HELPER_DIR="${BLOOD_PHONE_HELPER_DIR:-$HOME/.blood-phone/bin}"
HELPER_DEST="${HELPER_DIR}/phone"

die() {
  printf 'blood-phone installer: %s\n' "$*" >&2
  exit 1
}

warn() {
  printf 'blood-phone installer: warning: %s\n' "$*" >&2
}

detect_target() {
  os=$(uname -s)
  arch=$(uname -m)
  case "$os" in
    Darwin)
      case "$arch" in
        arm64|aarch64) printf 'darwin-arm64' ;;
        x86_64|amd64) printf 'darwin-x64' ;;
        *) die "unsupported macOS architecture: $arch" ;;
      esac
      ;;
    Linux)
      case "$arch" in
        x86_64|amd64) printf 'linux-x64' ;;
        arm64|aarch64) printf 'linux-arm64' ;;
        *) die "unsupported Linux architecture: $arch" ;;
      esac
      ;;
    *)
      die "unsupported operating system: $os (build from source with Blood 0.0.22)"
      ;;
  esac
}

detect_helper_triple() {
  case "$1" in
    darwin-arm64) printf 'aarch64-apple-darwin' ;;
    darwin-x64) printf 'x86_64-apple-darwin' ;;
    linux-x64) printf 'x86_64-unknown-linux-gnu' ;;
    linux-arm64) printf 'aarch64-unknown-linux-gnu' ;;
    *) printf '' ;;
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

download_optional() {
  url=$1
  dest=$2
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --connect-timeout 15 --max-time 60 "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -T 60 --tries=1 -O "$dest" "$url"
  else
    return 1
  fi
}

lookup_sha256() {
  archive=$1
  sums_file=$2
  awk -v f="$archive" '
    {
      name = $2
      sub(/^\*/, "", name)
      n = split(name, parts, "/")
      base = parts[n]
      if (name == f || base == f) {
        print tolower($1)
        exit
      }
    }
  ' "$sums_file"
}

install_ios_helper() {
  if [ "${BLOOD_PHONE_NO_IOS_HELPER:-0}" = "1" ]; then
    return 0
  fi
  if [ -x "$HELPER_DEST" ]; then
    return 0
  fi
  if command -v phone >/dev/null 2>&1 || command -v phone-cli >/dev/null 2>&1; then
    return 0
  fi

  helper_triple=$(detect_helper_triple "$TARGET")
  if [ -z "$helper_triple" ]; then
    return 0
  fi
  if [ "$helper_triple" = "aarch64-unknown-linux-gnu" ] && [ -z "$HELPER_VERSION_RAW" ] && [ -z "$HELPER_BASE_RAW" ]; then
    warn "no prebuilt phone-cli archive for ${helper_triple}; skipping companion iOS 27+ helper (Android adb and loopback WDA still work)"
    return 0
  fi

  case "$HELPER_VERSION" in
    v*) helper_tag="$HELPER_VERSION" ;;
    *) helper_tag="v$HELPER_VERSION" ;;
  esac

  clean_helper_base=$(printf '%s' "$HELPER_BASE_URL" | sed 's#/*$##')
  case "$clean_helper_base" in
    */download) helper_dir_url="${clean_helper_base}/${helper_tag}" ;;
    *) helper_dir_url="${clean_helper_base}/download/${helper_tag}" ;;
  esac

  helper_archive="phone-cli-${helper_tag}-${helper_triple}.tar.gz"
  helper_archive_url="${helper_dir_url}/${helper_archive}"
  helper_sums_url="${helper_dir_url}/SHA256SUMS.txt"

  helper_tmp="$TMPDIR/ios-helper"
  if ! mkdir -p "$helper_tmp" 2>/dev/null; then
    warn "could not create temporary directory ${helper_tmp}; skipping companion iOS 27+ helper"
    return 0
  fi

  printf 'Downloading companion iOS 27+ helper %s...\n' "$helper_archive"
  if ! download_optional "$helper_archive_url" "$helper_tmp/$helper_archive" 2>/dev/null; then
    warn "could not download companion iOS 27+ helper from ${helper_archive_url}; Android adb and loopback WDA still work"
    return 0
  fi
  if ! download_optional "$helper_sums_url" "$helper_tmp/SHA256SUMS.txt" 2>/dev/null; then
    warn "could not download SHA256SUMS.txt for companion iOS 27+ helper; skipping helper install"
    return 0
  fi

  helper_expected=$(lookup_sha256 "$helper_archive" "$helper_tmp/SHA256SUMS.txt")
  if [ -z "$helper_expected" ]; then
    warn "SHA256SUMS.txt did not contain ${helper_archive}; skipping companion iOS 27+ helper"
    return 0
  fi

  helper_actual=$(sha256_file "$helper_tmp/$helper_archive" | tr '[:upper:]' '[:lower:]')
  if [ "$helper_actual" != "$helper_expected" ]; then
    warn "SHA-256 mismatch for ${helper_archive}; refusing to install companion iOS 27+ helper"
    return 0
  fi

  if ! tar -xzf "$helper_tmp/$helper_archive" -C "$helper_tmp" 2>/dev/null; then
    warn "failed to extract ${helper_archive}; skipping companion iOS 27+ helper"
    return 0
  fi
  if [ ! -f "$helper_tmp/phone" ]; then
    warn "archive ${helper_archive} did not contain phone binary; skipping companion iOS 27+ helper"
    return 0
  fi

  if ! mkdir -p "$HELPER_DIR" 2>/dev/null \
    || ! cp "$helper_tmp/phone" "$HELPER_DEST.tmp" 2>/dev/null \
    || ! chmod 755 "$HELPER_DEST.tmp" 2>/dev/null \
    || ! mv "$HELPER_DEST.tmp" "$HELPER_DEST" 2>/dev/null; then
    rm -f "$HELPER_DEST.tmp" 2>/dev/null || true
    warn "could not write companion iOS 27+ helper to ${HELPER_DEST}; Android adb and loopback WDA still work"
    return 0
  fi
  printf 'Installed companion iOS 27+ helper to %s\n' "$HELPER_DEST"
}

TARGET=$(detect_target)
ARCHIVE="blood-phone-${TARGET}.tar.gz"
CLEAN_BASE=$(printf '%s' "$BASE_URL" | sed 's#/*$##')

if [ "$VERSION" = "latest" ]; then
  case "$CLEAN_BASE" in
    */latest/download) DOWNLOAD_DIR="$CLEAN_BASE" ;;
    *) DOWNLOAD_DIR="${CLEAN_BASE}/latest/download" ;;
  esac
else
  case "$VERSION" in
    v*) TAG="$VERSION" ;;
    *) TAG="v$VERSION" ;;
  esac
  case "$CLEAN_BASE" in
    */download) DOWNLOAD_DIR="${CLEAN_BASE}/${TAG}" ;;
    *) DOWNLOAD_DIR="${CLEAN_BASE}/download/${TAG}" ;;
  esac
fi

ARCHIVE_URL="${DOWNLOAD_DIR}/${ARCHIVE}"
CHECKSUMS_URL="${DOWNLOAD_DIR}/SHA256SUMS.txt"

TMPDIR=$(mktemp -d)
trap 'rm -rf "$TMPDIR"' EXIT INT TERM

printf 'Downloading %s...\n' "$ARCHIVE"
download "$ARCHIVE_URL" "$TMPDIR/$ARCHIVE"
download "$CHECKSUMS_URL" "$TMPDIR/SHA256SUMS.txt"

EXPECTED=$(lookup_sha256 "$ARCHIVE" "$TMPDIR/SHA256SUMS.txt")
[ -n "$EXPECTED" ] || die "SHA256SUMS.txt did not contain $ARCHIVE"

ACTUAL=$(sha256_file "$TMPDIR/$ARCHIVE" | tr '[:upper:]' '[:lower:]')
[ "$ACTUAL" = "$EXPECTED" ] || die "SHA-256 mismatch for $ARCHIVE (expected $EXPECTED, got $ACTUAL)"

tar -xzf "$TMPDIR/$ARCHIVE" -C "$TMPDIR"
[ -f "$TMPDIR/blood-phone" ] || die "archive did not contain blood-phone binary"

mkdir -p "$INSTALL_DIR"
cp "$TMPDIR/blood-phone" "$INSTALL_DIR/blood-phone"
chmod 755 "$INSTALL_DIR/blood-phone"

printf 'Installed blood-phone to %s/blood-phone\n' "$INSTALL_DIR"

install_ios_helper

case ":${PATH:-}:" in
  *":$INSTALL_DIR:"*) ;;
  *) printf 'Add %s to your PATH: export PATH="%s:$PATH"\n' "$INSTALL_DIR" "$INSTALL_DIR" ;;
esac
