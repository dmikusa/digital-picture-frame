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

# Download the signed arm64 release package and its sidecars from a draft
# GitHub release into a temporary directory for pre-publish testing.
#
#   scripts/fetch-draft-deb.sh --tag v0.7.0
#
# The draft must already have been signed by the Sign Release Checksums
# workflow. Output is printed with the scp and install commands to use.

set -euo pipefail

TAG=""
ARCH="arm64"
OUT_DIR=""

usage() {
  cat <<'EOF'
Usage: scripts/fetch-draft-deb.sh --tag TAG [options]

Options:
  --tag TAG      Draft release tag, for example v0.7.0.
  --arch ARCH    Target architecture: arm64 or amd64 (default: arm64).
  --out DIR      Output directory (default: a new temp directory).
EOF
}

die() {
  echo "error: $*" >&2
  exit 1
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --tag)
      [ "$#" -ge 2 ] || die "--tag requires a value"
      TAG="$2"
      shift 2
      ;;
    --arch)
      [ "$#" -ge 2 ] || die "--arch requires a value"
      ARCH="$2"
      shift 2
      ;;
    --out)
      [ "$#" -ge 2 ] || die "--out requires a value"
      OUT_DIR="$2"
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

[ -n "$TAG" ] || die "--tag is required (try --help)"
case "$ARCH" in
  arm64 | amd64) ;;
  *) die "arch '$ARCH' is not supported (arm64 or amd64)" ;;
esac
command -v gh >/dev/null 2>&1 || die "gh is required (install and authenticate GitHub CLI)"

is_draft=$(gh release view "$TAG" --json isDraft --jq '.isDraft' 2>/dev/null) ||
  die "could not find GitHub release $TAG (or gh is not authenticated)"
[ "$is_draft" = "true" ] || die "release $TAG is not a draft; publish is already done"

assets=$(gh release view "$TAG" --json assets --jq '.assets[].name') ||
  die "could not list assets for $TAG"

deb=$(printf '%s\n' "$assets" | grep -E "^photo-frame-release-.*-${ARCH}\\.deb$" || true)
count=$(printf '%s\n' "$deb" | sed '/^$/d' | wc -l | tr -d ' ')
[ "$count" -ne 0 ] || die "draft $TAG has no photo-frame-release-*-${ARCH}.deb asset"
[ "$count" -eq 1 ] || die "draft $TAG has multiple ${ARCH} release packages; pass a release with one package"

sha="${deb}.sha256"
sig="${sha}.sig"
printf '%s\n' "$assets" | grep -Fxq "$sha" ||
  die "draft $TAG is missing $sha; wait for the build to finish"
printf '%s\n' "$assets" | grep -Fxq "$sig" ||
  die "draft $TAG is missing $sig; run the Sign Release Checksums workflow before downloading"

if [ -z "$OUT_DIR" ]; then
  OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/photo-frame-draft.XXXXXX")"
else
  mkdir -p "$OUT_DIR"
  OUT_DIR="$(cd "$OUT_DIR" && pwd)"
fi

gh release download "$TAG" \
  --dir "$OUT_DIR" \
  --pattern "$deb" \
  --pattern "$sha" \
  --pattern "$sig" \
  --clobber

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$OUT_DIR" && sha256sum -c "$sha" >/dev/null)
else
  (cd "$OUT_DIR" && shasum -a 256 -c "$sha" >/dev/null)
fi

echo "Downloaded signed draft package to: $OUT_DIR"
echo "Files:"
printf '  %s\n' "$deb" "$sha" "$sig"
echo
echo "Copy to the frame:"
echo "  scp \"$OUT_DIR/$deb\" \"$OUT_DIR/$sha\" \"$OUT_DIR/$sig\" admin@photo-frame:"
echo
echo "Then on the frame:"
echo "  sudo photo-frame-update install ~admin/$deb"
