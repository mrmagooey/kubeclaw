#!/usr/bin/env bash
# scripts/install-helm.sh DIR - install the pinned helm into DIR (linux-amd64 only), verifying the sha256 BEFORE extracting.
# Used by the docs job of .github/workflows/ci.yml and by hand on a development host (`scripts/install-helm.sh ~/.local/bin`).
# A helm bump is a deliberate edit of the two constants below.
#
# Environment (test hooks): HELM_DOWNLOAD_BASE (default https://get.helm.sh; anything but https must be file://), and
# HELM_SHA256_OVERRIDE, honoured only when HELM_DOWNLOAD_BASE is file://.
set -euo pipefail

HELM_VERSION=v3.16.3
# The value of https://get.helm.sh/helm-v3.16.3-linux-amd64.tar.gz.sha256sum (fetched 2026-12-02).
HELM_SHA256=f5355c79190951eed23c5432a3b920e071f4c00a64f75e077de0dd4cb7b294ea
readonly HELM_VERSION HELM_SHA256

die() { echo "install-helm.sh: $*" >&2; exit 1; }

[ "$#" -eq 1 ] && [ -n "$1" ] || die "usage: scripts/install-helm.sh DIR"
DIR="$1"
BASE="${HELM_DOWNLOAD_BASE:-https://get.helm.sh}"
WANT_SHA256="$HELM_SHA256"
case "$BASE" in
  https://*) ;;
  file://*) WANT_SHA256="${HELM_SHA256_OVERRIDE:-$HELM_SHA256}" ;;
  *) die "HELM_DOWNLOAD_BASE must start with https:// (or file:// in tests): $BASE" ;;
esac
[ "$(uname -s)-$(uname -m)" = "Linux-x86_64" ] || die "only linux-amd64 is supported here; install helm $HELM_VERSION by hand (https://helm.sh/docs/intro/install/)"

if [ -x "$DIR/helm" ] && [ "$("$DIR/helm" version --short 2>/dev/null | cut -d+ -f1)" = "$HELM_VERSION" ]; then
  echo "install-helm.sh: helm $HELM_VERSION is already in $DIR"
  exit 0
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
TARBALL="helm-$HELM_VERSION-linux-amd64.tar.gz"
curl -fsSL "$BASE/$TARBALL" -o "$TMP/$TARBALL" || die "download of $BASE/$TARBALL failed"
(cd "$TMP" && echo "$WANT_SHA256  $TARBALL" | sha256sum -c - >/dev/null 2>&1) \
  || die "sha256 of $TARBALL does not match the pinned $HELM_SHA256; nothing was installed"
mkdir -p "$DIR"
tar -xzf "$TMP/$TARBALL" --strip-components=1 -C "$DIR" linux-amd64/helm
chmod 0755 "$DIR/helm"
"$DIR/helm" version --short
