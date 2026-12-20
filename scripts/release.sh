#!/usr/bin/env bash
# scripts/release.sh VERSION [--publish] [--resume]
#
# Dry run (default): preflight, test (proto, both SDKs, both harnesses), packaging check of every publishable
# crate, build both static harness binaries + images, build the three core images (broker, coordinator,
# operator) and smoke-check them, write dist/, verify the built artifacts, print the maintainer steps
# --publish would run. Outward effects: none.
# --publish (MAINTAINER ONLY): preflight -> annotated tag -> push tag -> forge release -> upload
#   assets -> push the two conformance images and the three core images. Every step detects completion,
#   so --resume continues an interrupted run.
#
# Environment:
#   RELEASE_REMOTE              your git remote that holds $RELEASE_BRANCH (default: origin)
#   RELEASE_BRANCH              the branch the release commit must be contained in (default: main)
#   RELEASE_CORE_IMAGE_PREFIX   registry path of the core images (default: $RELEASE_REGISTRY_HOST/mrmagooey)
#   RELEASE_FORGE_URL           https base URL of a Forgejo/Gitea-compatible forge (required by --publish; the
#                               release step uses its /api/v1 releases API)
#   RELEASE_REPO                owner/name on that forge (default: mrmagooey/kubeclaw)
#   RELEASE_REGISTRY_HOST       image registry host (default: ghcr.io)
#
# Prerequisite: the commit must be contained in $RELEASE_REMOTE/$RELEASE_BRANCH: push it to main first
# (the publish preflight enforces it). charts/kubeclaw/Chart.yaml version and
# appVersion must equal VERSION.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
FORGE_URL="${RELEASE_FORGE_URL:-}"
REPO="${RELEASE_REPO:-mrmagooey/kubeclaw}"
REMOTE="${RELEASE_REMOTE:-origin}"
BRANCH="${RELEASE_BRANCH:-main}"
REGISTRY_HOST="${RELEASE_REGISTRY_HOST:-ghcr.io}"
IMAGE_REPO="${RELEASE_IMAGE_REPO:-$REGISTRY_HOST/mrmagooey/kubeclaw-conformance-channel}"
CAP_IMAGE_REPO="${RELEASE_CAP_IMAGE_REPO:-$REGISTRY_HOST/mrmagooey/kubeclaw-conformance-capability}"
CORE_PREFIX="${RELEASE_CORE_IMAGE_PREFIX:-$REGISTRY_HOST/mrmagooey}"
CORE_NAMES=(broker coordinator operator)
NETRC_FILE="${NETRC:-$HOME/.netrc}"
PACKAGING_CMD="${RELEASE_PACKAGING_CMD:-$ROOT/scripts/check-packaging.sh}"
VERIFY_CMD="${RELEASE_VERIFY_CMD:-$ROOT/scripts/verify-release-artifacts.sh}"

die() { echo "release.sh: $*" >&2; exit 1; }
log() { echo "== $* =="; }
usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//' >&2; exit "${1:-64}"; }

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
[ "$PUBLISH" = 0 ] || [ -n "$FORGE_URL" ] || die "--publish needs RELEASE_FORGE_URL (the https base URL of the forge)"
[ -z "$FORGE_URL" ] || [[ "$FORGE_URL" == https://* ]] || die "RELEASE_FORGE_URL must be https:// (the netrc password would travel in clear): $FORGE_URL"

TAG="v$VERSION"
FORGE_HOST="${FORGE_URL#*://}"; FORGE_HOST="${FORGE_HOST%%/*}"
API="$FORGE_URL/api/v1/repos/$REPO"
DIST="$ROOT/dist"
IMAGE_LOCAL="kubeclaw-conformance-channel:$VERSION"
BIN_NAME="kubeclaw-conformance-channel-$TAG-x86_64-linux-musl"
CAP_IMAGE_LOCAL="kubeclaw-conformance-capability:$VERSION"
CAP_BIN_NAME="kubeclaw-conformance-capability-$TAG-x86_64-linux-musl"

workspace_version() {
  awk '/^\[/{f=($0=="[workspace.package]")} f && /^version[ ]*=/{gsub(/[" ]/,"",$0); sub(/^version=/,"",$0); print; exit}' Cargo.toml
}

chart_field() { awk -F: -v k="$1" '$1==k {gsub(/["'"'"' \r]/,"",$2); print $2; exit}' charts/kubeclaw/Chart.yaml; }

# A2: the workspace version is VERSION, every publishable crate inherits it, and every first-party
# path dependency that carries a version literal carries VERSION.
check_versions() {
  local wv f k v bad=0
  wv="$(workspace_version)"
  [ "$wv" = "$VERSION" ] || die "workspace version is '$wv', not $VERSION (edit [workspace.package] in Cargo.toml and charts/kubeclaw/Chart.yaml)"
  [ -f charts/kubeclaw/Chart.yaml ] || die "charts/kubeclaw/Chart.yaml is missing"
  for k in version appVersion; do
    v="$(chart_field "$k")"
    [ "$v" = "$VERSION" ] || die "charts/kubeclaw/Chart.yaml $k is '$v', not $VERSION (edit it together with [workspace.package] in Cargo.toml)"
  done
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

# --publish only: the CHANGELOG section becomes the forgejo release body, so it must already read as a tagged release.
# docs/RELEASING.md lists every other file and test that changes at tag time.
check_changelog_tagged() {
  local heading
  heading="$(grep -m1 "^## \[$VERSION\]" CHANGELOG.md || true)"
  if grep -qiE -- ' - unreleased[[:space:]]*$' <<<"$heading"; then
    die "CHANGELOG.md heading is '$heading': set its date (## [$VERSION] - YYYY-MM-DD) and follow docs/RELEASING.md before --publish"
  fi
  local section
  section="$(awk -v h="## [$VERSION]" 'index($0,h)==1{f=1;next} /^## \[/{f=0} f' CHANGELOG.md)"
  if grep -qi 'Not tagged yet' <<<"$section"; then
    die "the CHANGELOG.md [$VERSION] section still says 'Not tagged yet': remove that paragraph (it would open the release notes) and follow docs/RELEASING.md"
  fi
}

preflight() {
  local t local_tag="" remote_tag="" dc rt
  for t in git cargo docker curl sha256sum ldd; do command -v "$t" >/dev/null || die "'$t' not found on PATH"; done
  [ -z "$(git status --porcelain)" ] || die "working tree is not clean (commit or stash first)"
  grep -q "^## \[$VERSION\]" CHANGELOG.md || die "CHANGELOG.md has no '## [$VERSION]' section"
  check_versions
  [ "$PUBLISH" = 1 ] || return 0
  check_changelog_tagged

  git rev-parse -q --verify "refs/tags/$TAG" >/dev/null && local_tag=1
  [ -z "$(git ls-remote --tags "$REMOTE" "refs/tags/$TAG")" ] || remote_tag=1
  if [ -n "$local_tag$remote_tag" ]; then
    [ "$RESUME" = 1 ] || die "tag $TAG already exists (use --resume to continue an interrupted release)"
    [ -n "$local_tag" ] || die "tag $TAG exists on $REMOTE but not locally: git fetch $REMOTE tag $TAG"
    [ "$(git rev-parse "$TAG^{commit}")" = "$(git rev-parse HEAD)" ] || die "tag $TAG does not point at HEAD"
    if [ -n "$remote_tag" ]; then   # the peeled (^{}) line, listed last, is the commit an annotated tag points at
      rt="$(git ls-remote --tags "$REMOTE" "refs/tags/$TAG" "refs/tags/$TAG^{}" | awk '{s=$1} END{print s}')"
      [ "$rt" = "$(git rev-parse HEAD)" ] || die "remote tag $TAG on $REMOTE does not point at HEAD ($rt)"
    fi
  fi
  git fetch -q "$REMOTE" "$BRANCH" || die "cannot fetch $REMOTE $BRANCH"
  git merge-base --is-ancestor HEAD FETCH_HEAD || die "HEAD is not contained in $REMOTE/$BRANCH (push the branch and merge first)"
  grep -Eq "^[[:space:]]*machine[[:space:]]+$FORGE_HOST([[:space:]]|\$)" "$NETRC_FILE" 2>/dev/null \
    || die "no 'machine $FORGE_HOST' entry in the netrc file $NETRC_FILE (needed for the release API)"
  dc="${DOCKER_CONFIG:-$HOME/.docker}/config.json"
  # Only the presence of a login is checkable offline; its validity is not (no portable authenticated
  # probe through a credsStore). The image push is therefore the LAST publish step and --resume re-runs it.
  grep -q "\"$REGISTRY_HOST\"" "$dc" 2>/dev/null || grep -Eq '"credsStore"|"credHelpers"' "$dc" 2>/dev/null \
    || die "no docker credentials for $REGISTRY_HOST (run: docker login $REGISTRY_HOST)"
}

# extract_kit TARGET IMAGE BINARY OUTNAME: build the Dockerfile TARGET, copy its static binary to dist/, check it, checksum it.
extract_kit() {
  local target="$1" image="$2" binary="$3" out="$4" cid
  log "build image $image (host docker)"
  DOCKER_BUILDKIT=1 docker build --load --provenance=false --sbom=false --target "$target" \
    -t "$image" -f e2e/images.Dockerfile "$ROOT"
  cid="$(docker create "$image")"
  docker cp "$cid:/usr/local/bin/$binary" "$DIST/$out"
  docker rm "$cid" >/dev/null
  chmod +x "$DIST/$out"
  [ "$(head -c4 "$DIST/$out" | od -An -tx1 | tr -d ' \n')" = 7f454c46 ] || die "$out is not an ELF executable"
  # glibc ldd says 'statically linked' for static-pie, 'not a dynamic executable' for non-PIE.
  ldd "$DIST/$out" 2>&1 | grep -Eq 'not a dynamic executable|statically linked' || die "$out is not statically linked"
  (cd "$DIST" && sha256sum "$out" > "$out.sha256")
}

# build_core_images: the broker, coordinator and operator targets of e2e/images.Dockerfile, tagged locally.
build_core_images() {
  local n
  for n in "${CORE_NAMES[@]}"; do
    log "build core image kubeclaw-$n:$VERSION (host docker)"
    DOCKER_BUILDKIT=1 docker build --load --provenance=false --sbom=false --target "$n" \
      -t "kubeclaw-$n:$VERSION" -f e2e/images.Dockerfile "$ROOT"
  done
}

# smoke_core_images: broker and coordinator must reject an unknown subcommand (non-zero, says so); the
# operator image has no entrypoint, so its tools are run by name.
smoke_core_images() {
  local n err
  for n in broker coordinator; do
    log "smoke check kubeclaw-$n:$VERSION"
    err="$(docker run --rm "kubeclaw-$n:$VERSION" bogus-subcommand 2>&1 >/dev/null)" && die "kubeclaw-$n:$VERSION: an unknown subcommand exited 0"
    grep -q 'unknown subcommand' <<<"$err" || die "kubeclaw-$n:$VERSION: an unknown subcommand did not report 'unknown subcommand' (got: $err)"
  done
  log "smoke check kubeclaw-operator:$VERSION"
  docker run --rm --entrypoint kubeclaw-store "kubeclaw-operator:$VERSION" --help >/dev/null \
    || die "kubeclaw-operator:$VERSION: kubeclaw-store --help failed"
}

build() {
  unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD
  rm -rf "$DIST"; mkdir -p "$DIST"
  log "cargo test (proto, both SDKs, both conformance harnesses)"
  cargo test -p kubeclaw-proto -p kubeclaw-capability-sdk -p kubeclaw-channel-sdk -p kubeclaw-conformance-channel -p kubeclaw-conformance-capability --all-features
  log "packaging check (every publishable crate)"
  "$PACKAGING_CMD"
  extract_kit conformance-channel "$IMAGE_LOCAL" kubeclaw-conformance-channel "$BIN_NAME"
  extract_kit conformance-capability "$CAP_IMAGE_LOCAL" kubeclaw-conformance-capability "$CAP_BIN_NAME"
  build_core_images
  smoke_core_images
  awk -v h="## [$VERSION]" 'index($0,h)==1{f=1;next} /^## \[/{f=0} f' CHANGELOG.md > "$DIST/RELEASE_NOTES-$TAG.md"
  grep -q '[^[:space:]]' "$DIST/RELEASE_NOTES-$TAG.md" || die "the CHANGELOG section for $VERSION is empty"
  log "verify the built artifacts"
  "$VERIFY_CMD" "$DIST/$BIN_NAME" "$IMAGE_LOCAL" "$DIST/$CAP_BIN_NAME" "$CAP_IMAGE_LOCAL"
}

# JSON-escape a string: backslash, quote and every control char U+0001-U+001F (NUL cannot occur in a bash string).
json_str() {
  local s="$1" out="" c i o n
  n=${#s}
  for ((i=0; i<n; i++)); do
    c="${s:i:1}"
    case "$c" in
      '\') out+='\\' ;;
      '"') out+='\"' ;;
      $'\n') out+='\n' ;;
      $'\r') out+='\r' ;;
      $'\t') out+='\t' ;;
      *) printf -v o '%d' "'$c"; if [ "$o" -lt 32 ]; then printf -v o '\\u%04x' "$o"; out+="$o"; else out+="$c"; fi ;;
    esac
  done
  printf '%s' "$out"
}
http_code() { curl -s -o /dev/null -w '%{http_code}' --netrc-file "$NETRC_FILE" "$@" || true; }
# POST that must answer 201 (curl -f would accept a 3xx and publish nothing).
post_201() { # WHAT curl-args...
  local what="$1" c; shift
  c="$(curl -sS -o /dev/null -w '%{http_code}' --netrc-file "$NETRC_FILE" -X POST "$@")" || c=000
  [ "$c" = 201 ] || die "$what: expected HTTP 201, got $c"
}
STEP=""; DONE=0
on_exit() {
  local rc=$?
  if [ "$rc" != 0 ] && [ -n "$STEP" ] && [ "$DONE" != 1 ]; then
    echo "release.sh: publish failed at step $STEP. Fix the cause, then continue (no second tag, no duplicate release) with:" >&2
    echo "  scripts/release.sh $VERSION --publish --resume" >&2
  fi
}

print_publish_commands() {
  cat <<TXT

Dry run complete. Artifacts are in $DIST. Nothing was tagged, pushed or published.

The tag $TAG versions five artifacts together: kubeclaw-proto, kubeclaw-capability-sdk, kubeclaw-channel-sdk,
kubeclaw-conformance-channel and kubeclaw-conformance-capability (all packaged and verified above; no registry
is used, consumers pin the tag with git = ..., tag = "$TAG"). The tag also names the three core images
(kubeclaw-broker, kubeclaw-coordinator, kubeclaw-operator) and the Helm chart charts/kubeclaw, built and smoke-checked above.

To publish (maintainer only; first make every tag-time edit listed in docs/RELEASING.md (CHANGELOG date and paragraph, guide,
scenario row, doc tests), commit, and merge to $BRANCH; --publish refuses an "unreleased" heading and a "Not tagged yet" paragraph):

  scripts/release.sh $VERSION --publish          # tag, push the tag, forgejo release with both kits, images; no registry
  scripts/release.sh $VERSION --publish --resume # continue after a failure

which runs, in order:
  git tag -a $TAG -m "KubeClaw $TAG"
  git push $REMOTE refs/tags/$TAG
  curl --netrc-file $NETRC_FILE -X POST $API/releases
  curl --netrc-file $NETRC_FILE -X POST -F attachment=@... $API/releases/ID/assets?name=...   (both kits: binary, .sha256)
  docker tag $IMAGE_LOCAL $IMAGE_REPO:$VERSION && docker push $IMAGE_REPO:$VERSION
  docker tag $CAP_IMAGE_LOCAL $CAP_IMAGE_REPO:$VERSION && docker push $CAP_IMAGE_REPO:$VERSION
  # then pushes the three core images (built by the dry run)
  docker tag kubeclaw-broker:$VERSION $CORE_PREFIX/kubeclaw-broker:$VERSION && docker push $CORE_PREFIX/kubeclaw-broker:$VERSION
  docker tag kubeclaw-coordinator:$VERSION $CORE_PREFIX/kubeclaw-coordinator:$VERSION && docker push $CORE_PREFIX/kubeclaw-coordinator:$VERSION
  docker tag kubeclaw-operator:$VERSION $CORE_PREFIX/kubeclaw-operator:$VERSION && docker push $CORE_PREFIX/kubeclaw-operator:$VERSION
TXT
}

# push_if_absent LOCAL REMOTE LABEL: pushes REMOTE unless the registry already has it. Only a "not found" answer from
# `docker manifest inspect` means absent; any other failure (auth, network, registry error) aborts instead of pushing.
push_if_absent() {
  local local_ref="$1" remote_ref="$2" label="$3" err
  if err="$(docker manifest inspect "$remote_ref" 2>&1 >/dev/null)"; then echo "$label exists; skipping"; return 0; fi
  if printf '%s' "$err" | grep -qiE 'no such manifest|manifest unknown|name unknown|repository name not known|not found'; then
    docker tag "$local_ref" "$remote_ref"; docker push "$remote_ref"
  else
    die "docker manifest inspect $remote_ref failed, and not with 'not found': $err"
  fi
}

publish() {
  local body rel id f c url tmp n
  trap on_exit EXIT
  STEP="1/5 tag"; log "1/5 tag $TAG"
  if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then echo "tag exists locally; skipping"
  else git tag -a "$TAG" -m "KubeClaw $TAG"; fi

  STEP="2/5 push tag"; log "2/5 push tag"
  if [ -n "$(git ls-remote --tags "$REMOTE" "refs/tags/$TAG")" ]; then echo "tag already on $REMOTE; skipping"
  else git push "$REMOTE" "refs/tags/$TAG"; fi

  STEP="3/5 forgejo release"; log "3/5 forgejo release"
  c="$(http_code "$API/releases/tags/$TAG")"
  case "$c" in
    200) echo "release exists; skipping" ;;
    404)
      body="$DIST/release-body.json"
      printf '{"tag_name":"%s","name":"KubeClaw %s","body":"%s","draft":false,"prerelease":false}' \
        "$TAG" "$TAG" "$(json_str "$(cat "$DIST/RELEASE_NOTES-$TAG.md")")" > "$body"
      post_201 "create release" -H 'Content-Type: application/json' --data @"$body" "$API/releases" ;;
    *) die "checking for release $TAG: unexpected HTTP $c" ;;
  esac

  STEP="4/5 assets"; log "4/5 assets"
  rel="$(curl -fsS --netrc-file "$NETRC_FILE" "$API/releases/tags/$TAG")"
  id="$(grep -o '"id":[0-9]*' <<<"$rel" | head -1 | cut -d: -f2 || true)"
  [ -n "$id" ] || die "cannot read the release id from the API response"
  for f in "$BIN_NAME" "$BIN_NAME.sha256" "$CAP_BIN_NAME" "$CAP_BIN_NAME.sha256"; do
    if grep -q "\"name\":\"$f\"" <<<"$rel"; then
      echo "asset $f exists; skipping"
      if [ "$f" = "$BIN_NAME" ] || [ "$f" = "$CAP_BIN_NAME" ]; then   # a rebuilt binary must be the published one, or the .sha256 would lie
        url="$(grep -o "\"browser_download_url\":\"[^\"]*/$f\"" <<<"$rel" | head -1 | sed -E 's/^"browser_download_url":"//;s/"$//' || true)"
        [ -n "$url" ] || die "cannot find the download URL of the published $f"
        tmp="$(mktemp)"
        curl -fsS --netrc-file "$NETRC_FILE" -o "$tmp" "$url" || { rm -f "$tmp"; die "cannot download the published $f"; }
        [ "$(sha256sum < "$tmp")" = "$(sha256sum < "$DIST/$f")" ] \
          || { rm -f "$tmp"; die "the published $f does not match the freshly built binary (not reproducible); refusing to upload a checksum that would not describe it"; }
        rm -f "$tmp"
      fi
    else post_201 "upload $f" -F "attachment=@$DIST/$f" "$API/releases/$id/assets?name=$f"; fi
  done

  STEP="5/5 images"; log "5/5 images $IMAGE_REPO:$VERSION, $CAP_IMAGE_REPO:$VERSION and $CORE_PREFIX/kubeclaw-{${CORE_NAMES[*]// /,}}:$VERSION"
  push_if_absent "$IMAGE_LOCAL" "$IMAGE_REPO:$VERSION" "image"
  push_if_absent "$CAP_IMAGE_LOCAL" "$CAP_IMAGE_REPO:$VERSION" "capability image"
  for n in "${CORE_NAMES[@]}"; do
    push_if_absent "kubeclaw-$n:$VERSION" "$CORE_PREFIX/kubeclaw-$n:$VERSION" "core image kubeclaw-$n"
  done
  DONE=1
  echo "published $TAG"
  cat <<TXT

Next steps (before closing #41; the tag-time edit list is docs/RELEASING.md):
  1. From a network OUTSIDE the forge's LAN: scripts/verify-consumer.sh --tag $TAG
     (a PASS from the LAN only proves the LAN path).
  2. docker run the published image $IMAGE_REPO:$VERSION against an adapter.
  3. docker run --rm $CAP_IMAGE_REPO:$VERSION --help (the capability kit).
  4. Install the chart: helm install kubeclaw charts/kubeclaw -n kubeclaw --create-namespace --wait
     (charts/kubeclaw/README.md; docs/INSTALL.md "Install with Helm").
TXT
}

preflight
build
if [ "$PUBLISH" = 1 ]; then publish; else print_publish_commands; fi
