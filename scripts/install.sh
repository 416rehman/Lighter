#!/bin/sh
# Install Lighter via signed APT/RPM repos or verified GitHub Release assets.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/416rehman/Lighter/main/scripts/install.sh | sh
#   sh scripts/install.sh [--version X.Y.Z] [--user | --appimage]

set -eu

REPO="${LIGHTER_REPO:-416rehman/Lighter}"
PAGES_BASE="${LIGHTER_PAGES_BASE:-https://blog.ahmadz.ai/Lighter}"
VERSION=""
MODE="auto"

usage() {
  cat <<'EOF'
Install Lighter via APT/DNF/Pacman repositories or verified GitHub Releases.

Usage:
  install.sh [options]

Options:
  --version <X.Y.Z>   Install a specific release version instead of latest
  --user              Install per-user tarball into ~/.local (no root)
  --appimage          Install AppImage into ~/.local/bin (Linux only, no root)
  -h, --help          Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      [ "$#" -ge 2 ] || { echo "install.sh: --version requires a value" >&2; exit 2; }
      VERSION="${2#v}"
      shift 2
      ;;
    --version=*)
      VERSION="${1#--version=}"
      VERSION="${VERSION#v}"
      shift
      ;;
    --user)
      MODE="user"
      shift
      ;;
    --appimage)
      MODE="appimage"
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "install.sh: unknown option '$1' (see --help)" >&2
      exit 2
      ;;
  esac
done

say() {
  printf '%s\n' "$*"
}

die() {
  printf 'install.sh: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1
}

url_ok() {
  url="$1"
  if need_cmd curl; then
    curl -fsSLI --proto '=https' --tlsv1.2 "$url" >/dev/null 2>&1
  elif need_cmd wget; then
    wget --spider -q "$url" >/dev/null 2>&1
  else
    return 1
  fi
}

fetch_to() {
  url="$1"
  dest="$2"
  if need_cmd curl; then
    curl -fL --proto '=https' --tlsv1.2 -sS "$url" -o "$dest"
  elif need_cmd wget; then
    wget -q "$url" -O "$dest"
  else
    die "curl or wget is required to download release assets"
  fi
}

fetch_text() {
  url="$1"
  if need_cmd curl; then
    curl -fsSL --proto '=https' --tlsv1.2 "$url"
  elif need_cmd wget; then
    wget -qO- "$url"
  else
    die "curl or wget is required"
  fi
}

resolve_latest_version() {
  if need_cmd curl; then
    final_url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest" 2>/dev/null || true)
    case "$final_url" in
      */releases/tag/v*)
        printf '%s\n' "${final_url##*/releases/tag/v}"
        return 0
        ;;
    esac
  fi

  api_json=$(fetch_text "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null || true)
  tag=$(printf '%s' "$api_json" | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
  if [ -n "$tag" ]; then
    printf '%s\n' "${tag#v}"
    return 0
  fi

  die "no published GitHub Release found for $REPO yet; check https://github.com/$REPO/releases or build from source"
}

sha256_file() {
  file="$1"
  if need_cmd sha256sum; then
    sha256sum "$file" | awk '{print $1}'
  elif need_cmd shasum; then
    shasum -a 256 "$file" | awk '{print $1}'
  elif need_cmd openssl; then
    openssl dgst -sha256 "$file" | awk '{print $NF}'
  else
    die "sha256sum, shasum, or openssl is required to verify downloads"
  fi
}

verify_checksum() {
  sums_file="$1"
  asset_name="$2"
  asset_path="$3"

  expected=$(awk -v name="$asset_name" '
    {
      f = $2
      sub(/^\*/, "", f)
      if (f == name) { print $1; exit }
    }
  ' "$sums_file")
  [ -n "$expected" ] || die "checksum for $asset_name not found in SHA256SUMS"

  actual=$(sha256_file "$asset_path")
  if [ "$actual" != "$expected" ]; then
    die "SHA-256 mismatch for $asset_name (expected $expected, got $actual)"
  fi
  say "Verified SHA-256 for $asset_name"
}

run_root() {
  if [ "$(id -u)" -eq 0 ]; then
    "$@"
  elif need_cmd sudo; then
    sudo "$@"
  else
    die "root privileges or sudo are required for system package installation (re-run with --user for a home install)"
  fi
}

OS=$(uname -s)
RAW_ARCH=$(uname -m)

case "$OS" in
  Linux) OS_KIND="linux" ;;
  Darwin) OS_KIND="macos" ;;
  *) die "unsupported OS '$OS'; download installers from https://github.com/$REPO/releases" ;;
esac

case "$RAW_ARCH" in
  x86_64|amd64)
    ARCH_GNU="x86_64"
    ARCH_DEB="amd64"
    ;;
  aarch64|arm64)
    ARCH_GNU="aarch64"
    ARCH_DEB="arm64"
    ;;
  *)
    die "unsupported CPU architecture '$RAW_ARCH'"
    ;;
esac

if [ "$MODE" = "appimage" ] && [ "$OS_KIND" != "linux" ]; then
  die "--appimage is only supported on Linux"
fi

TMPDIR=$(mktemp -d 2>/dev/null || mktemp -d -t lighter-install)
trap 'rm -rf "$TMPDIR"' EXIT INT TERM

# Prefer the signed APT, RPM or Pacman repository when available for automatic upgrades.
if [ "$OS_KIND" = "linux" ] && [ "$MODE" = "auto" ] && [ -z "$VERSION" ]; then
  if need_cmd apt-get && need_cmd dpkg && url_ok "$PAGES_BASE/apt/lighter.gpg"; then
    say "Configuring signed Lighter APT repository..."
    fetch_to "$PAGES_BASE/apt/lighter.gpg" "$TMPDIR/lighter.gpg"
    printf 'deb [arch=amd64,arm64 signed-by=/usr/share/keyrings/lighter.gpg] %s/apt stable main\n' "$PAGES_BASE" > "$TMPDIR/lighter.list"
    run_root install -Dm644 "$TMPDIR/lighter.gpg" /usr/share/keyrings/lighter.gpg
    run_root install -Dm644 "$TMPDIR/lighter.list" /etc/apt/sources.list.d/lighter.list
    run_root apt-get update
    run_root apt-get install -y lighter-app
    say "Installed lighter-app via APT (updates automatically with apt upgrade)."
    exit 0
  elif need_cmd dnf && url_ok "$PAGES_BASE/rpm/lighter-app.repo"; then
    say "Configuring signed Lighter DNF repository..."
    fetch_to "$PAGES_BASE/rpm/lighter-app.repo" "$TMPDIR/lighter-app.repo"
    run_root install -Dm644 "$TMPDIR/lighter-app.repo" /etc/yum.repos.d/lighter-app.repo
    run_root dnf install -y lighter-app
    say "Installed lighter-app via DNF (updates automatically with dnf upgrade)."
    exit 0
  elif need_cmd zypper && url_ok "$PAGES_BASE/rpm/lighter-app.repo"; then
    say "Configuring signed Lighter Zypper repository..."
    fetch_to "$PAGES_BASE/rpm/RPM-GPG-KEY-lighter" "$TMPDIR/RPM-GPG-KEY-lighter"
    fetch_to "$PAGES_BASE/rpm/lighter-app.repo" "$TMPDIR/lighter-app.repo"
    run_root rpm --import "$TMPDIR/RPM-GPG-KEY-lighter"
    run_root install -Dm644 "$TMPDIR/lighter-app.repo" /etc/zypp/repos.d/lighter-app.repo
    run_root zypper --gpg-auto-import-keys refresh lighter-app
    run_root zypper install -y lighter-app
    say "Installed lighter-app via Zypper."
    exit 0
  elif need_cmd pacman && need_cmd pacman-key && url_ok "$PAGES_BASE/arch/$ARCH_GNU/lighter.db"; then
    say "Configuring signed Lighter Arch repository..."
    fetch_to "$PAGES_BASE/arch/lighter.gpg" "$TMPDIR/lighter.gpg"
    fetch_to "$PAGES_BASE/arch/key-fingerprint.txt" "$TMPDIR/key-fingerprint.txt"
    fpr=$(tr -d '[:space:]' < "$TMPDIR/key-fingerprint.txt")
    [ -n "$fpr" ] || die "empty GPG fingerprint from $PAGES_BASE/arch/key-fingerprint.txt"
    run_root pacman-key --add "$TMPDIR/lighter.gpg"
    run_root pacman-key --lsign-key "$fpr"
    if ! grep -qxF '[lighter]' /etc/pacman.conf 2>/dev/null; then
      printf '\n[lighter]\nSigLevel = Required DatabaseRequired\nServer = %s/arch/$arch\n' "$PAGES_BASE" > "$TMPDIR/pacman-lighter.conf"
      run_root sh -c "cat '$TMPDIR/pacman-lighter.conf' >> /etc/pacman.conf"
    fi
    run_root pacman -Sy --noconfirm lighter-app-bin
    say "Installed lighter-app-bin via pacman (updates automatically with pacman -Syu)."
    exit 0
  fi
fi

if [ -z "$VERSION" ]; then
  VERSION=$(resolve_latest_version)
fi
TAG="v$VERSION"
BASE_URL="https://github.com/$REPO/releases/download/$TAG"

say "Installing Lighter $VERSION ($OS_KIND/$ARCH_GNU)..."

SUMS_PATH="$TMPDIR/SHA256SUMS"
fetch_to "$BASE_URL/SHA256SUMS" "$SUMS_PATH"

install_tarball() {
  asset="$1"
  install_dir="$HOME/.local/lib/lighter"
  bin_dir="$HOME/.local/bin"

  fetch_to "$BASE_URL/$asset" "$TMPDIR/$asset"
  verify_checksum "$SUMS_PATH" "$asset" "$TMPDIR/$asset"

  mkdir -p "$TMPDIR/extract" "$install_dir" "$bin_dir"
  tar -xf "$TMPDIR/$asset" -C "$TMPDIR/extract"
  unpacked="$TMPDIR/extract/${asset%.tar.xz}"
  [ -d "$unpacked" ] || die "unexpected archive layout inside $asset"

  rm -rf "$install_dir"
  mv "$unpacked" "$install_dir"
  ln -sf "$install_dir/lighter" "$bin_dir/lighter"
  if [ -e "$install_dir/lighter-app" ]; then
    ln -sf "$install_dir/lighter-app" "$bin_dir/lighter-app"
  fi
  if [ "$OS_KIND" = "linux" ]; then
    "$install_dir/lighter" shell install || true
  fi
  say "Installed to $install_dir and linked into $bin_dir"
  case ":${PATH:-}:" in
    *":$bin_dir:"*) ;;
    *) say "Add $bin_dir to your PATH to run 'lighter' from any shell." ;;
  esac
}

if [ "$OS_KIND" = "macos" ]; then
  if [ "$MODE" = "user" ]; then
    install_tarball "lighter-$VERSION-macos-universal.tar.xz"
  else
    say "For the macOS desktop app, download Lighter-$VERSION-universal.dmg from:"
    say "  https://github.com/$REPO/releases/tag/$TAG"
    say "Installing the universal CLI/server tarball to ~/.local/lib/lighter..."
    install_tarball "lighter-$VERSION-macos-universal.tar.xz"
  fi
  exit 0
fi

if [ "$MODE" = "appimage" ]; then
  ASSET="Lighter-$VERSION-$ARCH_GNU.AppImage"
  BIN_DIR="$HOME/.local/bin"
  fetch_to "$BASE_URL/$ASSET" "$TMPDIR/$ASSET"
  verify_checksum "$SUMS_PATH" "$ASSET" "$TMPDIR/$ASSET"
  mkdir -p "$BIN_DIR"
  chmod +x "$TMPDIR/$ASSET"
  mv "$TMPDIR/$ASSET" "$BIN_DIR/$ASSET"
  ln -sf "$BIN_DIR/$ASSET" "$BIN_DIR/Lighter.AppImage"
  ln -sf "$BIN_DIR/$ASSET" "$BIN_DIR/lighter"
  "$BIN_DIR/$ASSET" lighter shell install || true
  say "Installed $BIN_DIR/$ASSET"
  exit 0
fi

if [ "$MODE" = "user" ]; then
  install_tarball "lighter-$VERSION-linux-$ARCH_GNU.tar.xz"
  exit 0
fi

if need_cmd apt-get && need_cmd dpkg; then
  ASSET="lighter-app_${VERSION}-1_${ARCH_DEB}.deb"
  fetch_to "$BASE_URL/$ASSET" "$TMPDIR/$ASSET"
  verify_checksum "$SUMS_PATH" "$ASSET" "$TMPDIR/$ASSET"
  run_root apt-get install -y "$TMPDIR/$ASSET"
  say "Installed package lighter-app via apt."
elif need_cmd dnf; then
  ASSET="lighter-app-${VERSION}-1.${ARCH_GNU}.rpm"
  fetch_to "$BASE_URL/$ASSET" "$TMPDIR/$ASSET"
  verify_checksum "$SUMS_PATH" "$ASSET" "$TMPDIR/$ASSET"
  run_root dnf install -y "$TMPDIR/$ASSET"
  say "Installed package lighter-app via dnf."
elif need_cmd zypper; then
  ASSET="lighter-app-${VERSION}-1.${ARCH_GNU}.rpm"
  fetch_to "$BASE_URL/$ASSET" "$TMPDIR/$ASSET"
  verify_checksum "$SUMS_PATH" "$ASSET" "$TMPDIR/$ASSET"
  run_root zypper --no-refresh install --allow-unsigned-rpm -y "$TMPDIR/$ASSET"
  say "Installed package lighter-app via zypper."
else
  if [ -f /etc/arch-release ]; then
    say "Tip: Arch users can build from source with packaging/arch/PKGBUILD or install lighter-app / lighter-app-bin from the AUR."
  fi
  install_tarball "lighter-$VERSION-linux-$ARCH_GNU.tar.xz"
fi
