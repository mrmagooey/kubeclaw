#!/usr/bin/env bash
# scripts/release.sh VERSION [--publish] [--resume]
#
# Dry run (default): preflight, test, packaging check, build the static harness binary + image, write
# dist/, verify the built artifacts, print the commands --publish would run. Outward effects: none.
# --publish (MAINTAINER ONLY): preflight -> annotated tag -> push tag -> forgejo release -> upload
#   assets -> push image. Every step detects completion, so --resume continues an interrupted run.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
FORGE_URL="${RELEASE_FORGE_URL:-https://forge.example}"
REPO="${RELEASE_REPO:-mrmagooey/kubeclaw-core}"
REMOTE="${RELEASE_REMOTE:-forgejo}"
BRANCH="${RELEASE_BRANCH:-v2}"
REGISTRY_HOST="${RELEASE_REGISTRY_HOST:-forge.example}"
IMAGE_REPO="${RELEASE_IMAGE_REPO:-$REGISTRY_HOST/mrmagooey/kubeclaw-conformance-channel}"
NETRC_FILE="${NETRC:-$HOME/.netrc}"
PACKAGING_CMD="${RELEASE_PACKAGING_CMD:-$ROOT/scripts/check-packaging.sh}"
VERIFY_CMD="${RELEASE_VERIFY_CMD:-$ROOT/scripts/verify-release-artifacts.sh}"

die() { echo "release.sh: $*" >&2; exit 1; }
log() { echo "== $* =="; }
usage() { sed -n '2,8p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2; exit "${1:-64}"; }

VERSION=""; PUBLISH=0; RESUME=0
for a in "$@"; do
  case "$a" in
    --publish) PUBLISH=1 ;;
    --resume) RESUME=1 ;;
    -h|--help) usage 0 ;;
    -*) usage 64 ;;
    *) [ -z "$VERSION" ] || usage 64; VERSION="$a" ;;
  esac
done
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "VERSION must be X.Y.Z (got '$VERSION')"
[ "$RESUME" = 0 ] || [ "$PUBLISH" = 1 ] || die "--resume requires --publish"

TAG="v$VERSION"
FORGE_HOST="${FORGE_URL#*://}"; FORGE_HOST="${FORGE_HOST%%/*}"
API="$FORGE_URL/api/v1/repos/$REPO"
DIST="$ROOT/dist"
IMAGE_LOCAL="kubeclaw-conformance-channel:$VERSION"
BIN_NAME="kubeclaw-conformance-channel-$TAG-x86_64-linux-musl"

workspace_version() {
  awk '/^\[/{f=($0=="[workspace.package]")} f && /^version[ ]*=/{gsub(/[" ]/,"",$0); sub(/^version=/,"",$0); print; exit}' Cargo.toml
}

# A2: the workspace version is VERSION, every publishable crate inherits it, and every first-party
# path dependency that carries a version literal carries VERSION.
check_versions() {
  local wv f v bad=0
  wv="$(workspace_version)"
  [ "$wv" = "$VERSION" ] || die "workspace version is '$wv', not $VERSION (edit [workspace.package] in Cargo.toml)"
  while IFS= read -r f; do
    [ "$f" = Cargo.toml ] && continue
    if ! grep -Eq '^publish[ ]*=[ ]*false' "$f"; then
      grep -Eq '^version\.workspace[ ]*=[ ]*true' "$f" \
        || { echo "release.sh: $f is publishable but does not use version.workspace = true" >&2; bad=1; }
    fi
    while IFS= read -r v; do
      [ "$v" = "$VERSION" ] || { echo "release.sh: $f: kubeclaw path dependency has version '$v', expected $VERSION" >&2; bad=1; }
    done < <(grep -E '^kubeclaw-[a-z-]+[ ]*=.*path[ ]*=.*version[ ]*=' "$f" | sed -E 's/.*version[ ]*=[ ]*"([^"]+)".*/\1/')
  done < <(git ls-files '*Cargo.toml')
  [ "$bad" = 0 ] || die "version check failed"
}

preflight() {
  local t local_tag="" remote_tag="" dc
  for t in git cargo docker curl sha256sum ldd; do command -v "$t" >/dev/null || die "'$t' not found on PATH"; done
  [ -z "$(git status --porcelain)" ] || die "working tree is not clean (commit or stash first)"
  grep -q "^## \[$VERSION\]" CHANGELOG.md || die "CHANGELOG.md has no '## [$VERSION]' section"
  check_versions
  [ "$PUBLISH" = 1 ] || return 0

  git rev-parse -q --verify "refs/tags/$TAG" >/dev/null && local_tag=1
  [ -z "$(git ls-remote --tags "$REMOTE" "refs/tags/$TAG")" ] || remote_tag=1
  if [ -n "$local_tag$remote_tag" ]; then
    [ "$RESUME" = 1 ] || die "tag $TAG already exists (use --resume to continue an interrupted release)"
    [ -n "$local_tag" ] || die "tag $TAG exists on $REMOTE but not locally: git fetch $REMOTE tag $TAG"
    [ "$(git rev-parse "$TAG^{commit}")" = "$(git rev-parse HEAD)" ] || die "tag $TAG does not point at HEAD"
  fi
  git fetch -q "$REMOTE" "$BRANCH" || die "cannot fetch $REMOTE $BRANCH"
  git merge-base --is-ancestor HEAD FETCH_HEAD || die "HEAD is not contained in $REMOTE/$BRANCH (push the branch and merge first)"
  grep -Eq "^[[:space:]]*machine[[:space:]]+$FORGE_HOST([[:space:]]|\$)" "$NETRC_FILE" 2>/dev/null \
    || die "no 'machine $FORGE_HOST' entry in the netrc file $NETRC_FILE (needed for the release API)"
  dc="${DOCKER_CONFIG:-$HOME/.docker}/config.json"
  grep -q "\"$REGISTRY_HOST\"" "$dc" 2>/dev/null || grep -Eq '"credsStore"|"credHelpers"' "$dc" 2>/dev/null \
    || die "no docker credentials for $REGISTRY_HOST (run: docker login $REGISTRY_HOST)"
}

build() {
  unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD
  rm -rf "$DIST"; mkdir -p "$DIST"
  log "cargo test (proto + conformance)"
  cargo test -p kubeclaw-proto -p kubeclaw-conformance-channel
  log "packaging check"
  "$PACKAGING_CMD"
  log "build image $IMAGE_LOCAL (host docker)"
  DOCKER_BUILDKIT=1 docker build --load --provenance=false --sbom=false --target conformance-channel \
    -t "$IMAGE_LOCAL" -f e2e/images.Dockerfile "$ROOT"
  local cid
  cid="$(docker create "$IMAGE_LOCAL")"
  docker cp "$cid:/usr/local/bin/kubeclaw-conformance-channel" "$DIST/$BIN_NAME"
  docker rm "$cid" >/dev/null
  chmod +x "$DIST/$BIN_NAME"
  ldd "$DIST/$BIN_NAME" 2>&1 | grep -q 'not a dynamic executable' || die "$BIN_NAME is not statically linked"
  (cd "$DIST" && sha256sum "$BIN_NAME" > "$BIN_NAME.sha256")
  awk -v h="## [$VERSION]" 'index($0,h)==1{f=1;next} /^## \[/{f=0} f' CHANGELOG.md > "$DIST/RELEASE_NOTES-$TAG.md"
  grep -q '[^[:space:]]' "$DIST/RELEASE_NOTES-$TAG.md" || die "the CHANGELOG section for $VERSION is empty"
  log "verify the built artifacts"
  "$VERIFY_CMD" "$DIST/$BIN_NAME" "$IMAGE_LOCAL"
}

json_str() { printf '%s' "$1" | sed ':a;N;$!ba;s/\\/\\\\/g;s/"/\\"/g;s/\t/\\t/g;s/\r//g;s/\n/\\n/g'; }
http_code() { curl -s -o /dev/null -w '%{http_code}' --netrc-file "$NETRC_FILE" "$@"; }

print_publish_commands() {
  cat <<TXT

Dry run complete. Artifacts are in $DIST. To publish (maintainer only):

  scripts/release.sh $VERSION --publish          # tag, push tag, forgejo release, assets, image
  scripts/release.sh $VERSION --publish --resume # continue after a failure

which runs, in order:
  git tag -a $TAG -m "KubeClaw $TAG"
  git push $REMOTE refs/tags/$TAG
  curl --netrc-file $NETRC_FILE -X POST $API/releases
  curl --netrc-file $NETRC_FILE -X POST -F attachment=@... $API/releases/ID/assets?name=...   (binary, .sha256)
  docker tag $IMAGE_LOCAL $IMAGE_REPO:$VERSION && docker push $IMAGE_REPO:$VERSION
TXT
}

publish() {
  local body rel id f
  log "1/5 tag $TAG"
  if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then echo "tag exists locally; skipping"
  else git tag -a "$TAG" -m "KubeClaw $TAG"; fi

  log "2/5 push tag"
  if [ -n "$(git ls-remote --tags "$REMOTE" "refs/tags/$TAG")" ]; then echo "tag already on $REMOTE; skipping"
  else git push "$REMOTE" "refs/tags/$TAG"; fi

  log "3/5 forgejo release"
  if [ "$(http_code "$API/releases/tags/$TAG")" = 200 ]; then echo "release exists; skipping"
  else
    body="$DIST/release-body.json"
    printf '{"tag_name":"%s","name":"KubeClaw %s","body":"%s","draft":false,"prerelease":false}' \
      "$TAG" "$TAG" "$(json_str "$(cat "$DIST/RELEASE_NOTES-$TAG.md")")" > "$body"
    curl -fsS --netrc-file "$NETRC_FILE" -X POST -H 'Content-Type: application/json' --data @"$body" "$API/releases" >/dev/null
  fi

  log "4/5 assets"
  rel="$(curl -fsS --netrc-file "$NETRC_FILE" "$API/releases/tags/$TAG")"
  id="$(printf '%s' "$rel" | grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)"
  [ -n "$id" ] || die "cannot read the release id from the API response"
  for f in "$BIN_NAME" "$BIN_NAME.sha256"; do
    if printf '%s' "$rel" | grep -q "\"name\":\"$f\""; then echo "asset $f exists; skipping"
    else curl -fsS --netrc-file "$NETRC_FILE" -X POST -F "attachment=@$DIST/$f" "$API/releases/$id/assets?name=$f" >/dev/null; fi
  done

  log "5/5 image $IMAGE_REPO:$VERSION"
  if docker manifest inspect "$IMAGE_REPO:$VERSION" >/dev/null 2>&1; then echo "image exists; skipping"
  else docker tag "$IMAGE_LOCAL" "$IMAGE_REPO:$VERSION"; docker push "$IMAGE_REPO:$VERSION"; fi
  echo "published $TAG"
}

preflight
build
if [ "$PUBLISH" = 1 ]; then publish; else print_publish_commands; fi
