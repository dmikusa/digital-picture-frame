#!/usr/bin/env bash
# Photo Frame Manager — DRM/GBM/EGL digital photo frame.
# Copyright (C) 2026 Daniel Mikusa <dan@mikusa.com>
#
# This program is free software: you can redistribute it and/or modify
# it under the terms of the GNU Affero General Public License as published by
# the Free Software Foundation, either version 3 of the License, or
# (at your option) any later version.
#
# This program is distributed in the hope that it will be useful,
# but WITHOUT ANY WARRANTY; without even the implied warranty of
# MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
# GNU Affero General Public License for more details.
#
# You should have received a copy of the GNU Affero General Public License
# along with this program. If not, see <https://www.gnu.org/licenses/>.

# Build an unsigned release package for photo-frame-update.
#
# The package has a unique Debian package name
# (`photo-frame-release-<sanitized-version>`) and installs only into
# `/opt/photo-frame/releases/<version>/`:
#
#   opt/photo-frame/releases/<version>/bin/photo-frame-manager
#   opt/photo-frame/releases/<version>/bin/photo-frame-display
#   opt/photo-frame/releases/<version>/bin/photo-frame-update
#   opt/photo-frame/releases/<version>/systemd/photo-frame-*.service
#
# Output, in the output directory:
#
#   photo-frame-release-<version>-<arch>.deb
#   photo-frame-release-<version>-<arch>.deb.sha256   (sha256sum format)
#
# This script does not sign anything and holds no key material. Sign the
# .sha256 file with scripts/sign-checksum.sh in the protected signing
# environment (or on a test machine with a test key); see docs/updates.md.

set -euo pipefail

VERSION="${VERSION:-}"
SEQUENCE="${SEQUENCE:-}"
ARCH="${ARCH:-arm64}"
OUT_DIR="${OUT_DIR:-dist/release}"
MIN_VERSION="${MIN_VERSION:-}"
MANAGER="${MANAGER:-target/release/photo-frame-manager}"
DISPLAY="${DISPLAY:-c/photo-frame-display}"
UPDATE="${UPDATE:-target/release/photo-frame-update}"
SYSTEMD_SRC="${SYSTEMD_SRC:-packaging}"

UNITS=(
  photo-frame-display.service
  photo-frame-manager.service
  photo-frame-hdmi-shutdown.service
  photo-frame-update-guard.service
)

usage() {
  cat <<'EOF'
Usage: scripts/build-release-deb.sh --version X.Y.Z --sequence N [options]

Required (flag or environment variable):
  --version VERSION      Release version; also the release directory name.
  --sequence N           Monotonic anti-rollback sequence (X-Photo-Frame-Sequence).

Options:
  --arch ARCH            Target architecture: arm64 or amd64 (default: arm64).
  --min-version VERSION  Oldest installed version the package supports.
  --out DIR              Output directory (default: dist/release).
  --manager PATH         Manager binary (default: target/release/photo-frame-manager).
  --display PATH         Display binary (default: c/photo-frame-display).
  --update PATH          Updater binary (default: target/release/photo-frame-update).
  --systemd-dir DIR      Directory with photo-frame-*.service files (default: packaging).

Environment:
  SOURCE_DATE_EPOCH      Pin file and package mtimes for a reproducible build.
                         Defaults to the last git commit time in a git checkout.
EOF
}

die() {
  echo "error: $*" >&2
  exit 1
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      [ "$#" -ge 2 ] || die "--version requires a value"
      VERSION="$2"
      shift 2
      ;;
    --sequence)
      [ "$#" -ge 2 ] || die "--sequence requires a value"
      SEQUENCE="$2"
      shift 2
      ;;
    --arch)
      [ "$#" -ge 2 ] || die "--arch requires a value"
      ARCH="$2"
      shift 2
      ;;
    --min-version)
      [ "$#" -ge 2 ] || die "--min-version requires a value"
      MIN_VERSION="$2"
      shift 2
      ;;
    --out)
      [ "$#" -ge 2 ] || die "--out requires a value"
      OUT_DIR="$2"
      shift 2
      ;;
    --manager)
      [ "$#" -ge 2 ] || die "--manager requires a value"
      MANAGER="$2"
      shift 2
      ;;
    --display)
      [ "$#" -ge 2 ] || die "--display requires a value"
      DISPLAY="$2"
      shift 2
      ;;
    --update)
      [ "$#" -ge 2 ] || die "--update requires a value"
      UPDATE="$2"
      shift 2
      ;;
    --systemd-dir)
      [ "$#" -ge 2 ] || die "--systemd-dir requires a value"
      SYSTEMD_SRC="$2"
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument '$1' (try --help)"
      ;;
  esac
done

[ -n "$VERSION" ] || die "--version is required (or set VERSION)"
[ -n "$SEQUENCE" ] || die "--sequence is required (or set SEQUENCE)"

# Must match is_safe_version() in src/update/mod.rs: the version becomes a
# release directory name, so reject anything that could escape releases/.
case "$VERSION" in
  .* | *[!A-Za-z0-9._+-]* | "") die "version '$VERSION' must match [A-Za-z0-9._+-]+ and not start with '.'" ;;
esac
[ "${#VERSION}" -le 64 ] || die "version is longer than 64 characters"

case "$SEQUENCE" in
  *[!0-9]* | "") die "sequence '$SEQUENCE' must be a non-negative integer" ;;
esac

case "$ARCH" in
  arm64 | aarch64) ARCH=arm64 ;;
  amd64 | x86_64) ARCH=amd64 ;;
  *) die "arch '$ARCH' is not supported (arm64 or amd64)" ;;
esac

if [ -n "$MIN_VERSION" ]; then
  case "$MIN_VERSION" in
    .* | *[!A-Za-z0-9._+-]* | "") die "min-version '$MIN_VERSION' must match [A-Za-z0-9._+-]+ and not start with '.'" ;;
  esac
  [ "${#MIN_VERSION}" -le 64 ] || die "min-version is longer than 64 characters"
fi

command -v dpkg-deb >/dev/null 2>&1 || die "dpkg-deb is required (run this on Debian/Ubuntu)"

for binary in "$MANAGER" "$DISPLAY" "$UPDATE"; do
  [ -f "$binary" ] || die "missing binary '$binary' (build it first: make c rust)"
  [ -x "$binary" ] || die "'$binary' is not executable"
done

for unit in "${UNITS[@]}"; do
  [ -f "${SYSTEMD_SRC}/${unit}" ] || die "missing systemd unit '${SYSTEMD_SRC}/${unit}'"
done

# Must match sanitize_package_version() in src/update/package.rs.
sanitize_pkg_version() {
  local value
  value="$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed 's/[^a-z0-9.+-]/-/g')"
  case "$value" in
    [a-z0-9]*) ;;
    *) value="v${value}" ;;
  esac
  printf '%s' "$value"
}

PKG_NAME="photo-frame-release-$(sanitize_pkg_version "$VERSION")"
DEB_NAME="photo-frame-release-${VERSION}-${ARCH}.deb"

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

stage="$(mktemp -d "${TMPDIR:-/tmp}/photo-frame-release.XXXXXX")"
tmp_deb="$(mktemp "${TMPDIR:-/tmp}/photo-frame-release.XXXXXX.deb")"
cleanup() {
  rm -rf "$stage"
  rm -f "$tmp_deb"
}
trap cleanup EXIT

release_dir="${stage}/opt/photo-frame/releases/${VERSION}"
mkdir -p "${stage}/DEBIAN" "${release_dir}/bin" "${release_dir}/systemd"
install -m 0755 "$MANAGER" "${release_dir}/bin/photo-frame-manager"
install -m 0755 "$DISPLAY" "${release_dir}/bin/photo-frame-display"
install -m 0755 "$UPDATE" "${release_dir}/bin/photo-frame-update"
for unit in "${UNITS[@]}"; do
  install -m 0644 "${SYSTEMD_SRC}/${unit}" "${release_dir}/systemd/${unit}"
done

installed_size="$(du -sk "${stage}/opt" | cut -f1)"

{
  printf 'Package: %s\n' "$PKG_NAME"
  printf 'Version: %s\n' "$VERSION"
  printf 'Architecture: %s\n' "$ARCH"
  printf 'Maintainer: Daniel Mikusa <dan@mikusa.com>\n'
  printf 'Section: graphics\n'
  printf 'Priority: optional\n'
  printf 'Depends: photo-frame-manager, imagemagick, libdrm2, libegl1, libgbm1\n'
  printf 'Recommends: usbmount, avahi-daemon\n'
  printf 'Installed-Size: %s\n' "$installed_size"
  printf 'X-Photo-Frame-Sequence: %s\n' "$SEQUENCE"
  if [ -n "$MIN_VERSION" ]; then
    printf 'X-Photo-Frame-Min-Version: %s\n' "$MIN_VERSION"
  fi
  printf 'Description: Photo Frame release %s\n' "$VERSION"
  printf ' Signed, versioned runtime release for the photo-frame system.\n'
} >"${stage}/DEBIAN/control"
chmod 0644 "${stage}/DEBIAN/control"

# The maintainer script only adopts the very first release. Once `current`
# exists, updates are owned by photo-frame-update and package postinst must be
# inert.
cat >"${stage}/DEBIAN/postinst" <<EOF
#!/bin/sh
set -e

case "\${1:-}" in
  configure)
    if [ -e /opt/photo-frame/current ] || [ -L /opt/photo-frame/current ]; then
      exit 0
    fi
    /opt/photo-frame/releases/${VERSION}/bin/photo-frame-update adopt "${VERSION}" ${SEQUENCE}
    ;;
  abort-upgrade|abort-remove|abort-deconfigure)
    ;;
  *)
    echo "postinst called with unknown argument \$1" >&2
    exit 1
    ;;
esac

exit 0
EOF
chmod 0755 "${stage}/DEBIAN/postinst"

# Stable mtime for reproducible output: SOURCE_DATE_EPOCH if set, else the
# commit time of the tree being built.
epoch="${SOURCE_DATE_EPOCH:-}"
if [ -z "$epoch" ]; then
  epoch="$(git log -1 --format=%ct 2>/dev/null || true)"
fi
[ -n "$epoch" ] || epoch=0

# BSD date takes -r <seconds>; GNU date takes -d @<seconds>.
touch_time="$(date -u -d "@${epoch}" +%Y%m%d%H%M.%S 2>/dev/null ||
  date -u -r "${epoch}" +%Y%m%d%H%M.%S 2>/dev/null || true)"
if [ -n "$touch_time" ]; then
  find "$stage" -exec touch -t "$touch_time" {} +
fi

if dpkg-deb --help 2>&1 | grep -q -- '--root-owner-group'; then
  dpkg-deb --root-owner-group --build "$stage" "$tmp_deb" >/dev/null
else
  dpkg-deb --build "$stage" "$tmp_deb" >/dev/null
fi
chmod 0644 "$tmp_deb"
mv -f "$tmp_deb" "${OUT_DIR}/${DEB_NAME}"

if command -v sha256sum >/dev/null 2>&1; then
  checksum_cmd=(sha256sum)
else
  checksum_cmd=(shasum -a 256)
fi
(
  cd "$OUT_DIR"
  "${checksum_cmd[@]}" "$DEB_NAME" >"${DEB_NAME}.sha256"
)

echo "package:  $PKG_NAME"
echo "deb:      ${OUT_DIR}/${DEB_NAME}"
echo "checksum: ${OUT_DIR}/${DEB_NAME}.sha256"
cat "${OUT_DIR}/${DEB_NAME}.sha256"
echo
echo "Unsigned. Sign the checksum in the release-signing workflow, or with a test key:"
echo "  UPDATE_SIGNING_KEY=... \\"
echo "    scripts/sign-checksum.sh ${OUT_DIR}/${DEB_NAME}.sha256 ${OUT_DIR}/${DEB_NAME}.sha256.sig"
