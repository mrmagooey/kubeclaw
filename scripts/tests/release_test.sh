#!/usr/bin/env bash
# scripts/tests/release_test.sh - unit test for scripts/release.sh (spec §8.1).
# Runs release.sh in a fixture git repo with git/curl/docker/cargo/ldd replaced by stubs that log
# their argv. Asserts that nothing outward happens in a dry run or after a failed preflight.
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REAL_GIT="$(command -v git)"; export REAL_GIT
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
FAILS=0
ELFC=$'\177ELFbinary'; export ELFC   # what the docker cp stub writes (ELF magic + payload)

ok()   { echo "ok   - $1"; }
bad()  { echo "FAIL - $1"; FAILS=$((FAILS+1)); }
check() { # check DESC CONDITION-EXIT-CODE
  if [ "$2" = 0 ]; then ok "$1"; else bad "$1"; fi
}

make_stubs() { # $1 = case dir
  local b="$1/bin"; mkdir -p "$b"
  printf '#!/usr/bin/env bash\necho "git $*" >> "$STUB_LOG"\n[ "$1" = push ] && exit 0\nexec "$REAL_GIT" "$@"\n' > "$b/git"
  cat > "$b/curl" <<'SH'
#!/usr/bin/env bash
# Stub forge. Knobs: STUB_RELEASE_EXISTS=1, STUB_ASSETS="name ...", STUB_ASSET_CONTENT, STUB_POST_STATUS, STUB_GET_STATUS.
echo "curl $*" >> "$STUB_LOG"
case "$*" in *--netrc-file*) ;; *) echo "STUB_VIOLATION: curl without --netrc-file: $*" >> "$STUB_LOG"; exit 2 ;; esac
url="${*: -1}"; out=""; prev=""
for a in "$@"; do [ "$prev" = -o ] && out="$a"; prev="$a"; done
case "$*" in
  *'-X POST'*)
    case "$url" in *assets\?name=*) case "$*" in *'attachment=@'*) ;; *) echo "STUB_VIOLATION: upload without attachment=@" >> "$STUB_LOG" ;; esac ;; esac
    case "$*" in *'%{http_code}'*) printf '%s' "${STUB_POST_STATUS:-201}" ;; esac; exit 0 ;;
  *'%{http_code}'*) if [ -n "${STUB_GET_STATUS:-}" ]; then printf '%s' "$STUB_GET_STATUS"
                    elif [ "${STUB_RELEASE_EXISTS:-0}" = 1 ]; then printf 200; else printf 404; fi ;;
  */dl/*) printf '%s' "${STUB_ASSET_CONTENT:-$ELFC}" > "$out" ;;
  */releases/tags/*)
    a=""; for n in ${STUB_ASSETS:-}; do a="$a{\"id\":1,\"name\":\"$n\",\"browser_download_url\":\"https://forgejo.test/dl/$n\"},"; done
    printf '{"id":7,"name":"KubeClaw","assets":[%s]}' "${a%,}" ;;
esac
exit 0
SH
  cat > "$b/docker" <<'SH'
#!/usr/bin/env bash
echo "docker $*" >> "$STUB_LOG"
case "$1" in
  create) echo cid123 ;;
  cp) printf '\177ELFbinary' > "$3" ;;
  manifest)
    [ -z "${STUB_MANIFEST_ERROR:-}" ] || { echo "error: denied: requested access to the resource is denied" >&2; exit 1; }
    [ "${STUB_IMAGE_EXISTS:-0}" = 1 ] || { echo "no such manifest: $3" >&2; exit 1; } ;;
  push) [ -z "${STUB_PUSH_FAIL:-}" ] || exit 1 ;;
  run)
    case "$*" in
      *bogus-subcommand*)
        case "${STUB_SMOKE_BAD:-}" in
          exit0) exit 0 ;;
          text) echo "something else entirely" >&2; exit 1 ;;
          *) echo "Error: unknown subcommand: bogus-subcommand" >&2; exit 1 ;;
        esac ;;
      *'--entrypoint kubeclaw-store'*) [ "${STUB_SMOKE_BAD:-}" != op ] || exit 1 ;;
    esac ;;
esac
exit 0
SH
  printf '#!/usr/bin/env bash\necho "cargo $*" >> "$STUB_LOG"\n' > "$b/cargo"
  printf '#!/usr/bin/env bash\necho "\tstatically linked"\n' > "$b/ldd"
  chmod +x "$b"/*
}

make_case() { # $1 = name -> sets C (case dir); builds fixture repo + bare remote
  C="$T/$1"; mkdir -p "$C/work/scripts" "$C/work/crates/proto" "$C/work/crates/store" "$C/work/crates/capability-sdk" "$C/work/crates/channel-sdk" "$C/work/conformance/channel" "$C/work/conformance/capability" "$C/work/charts/kubeclaw"
  cp "$SCRIPT_DIR/../release.sh" "$C/work/scripts/release.sh"
  (
    cd "$C/work"
    printf '[workspace]\nmembers = []\n[workspace.package]\nversion = "0.1.0"\n' > Cargo.toml
    printf '[package]\nname = "kubeclaw-proto"\nversion.workspace = true\n' > crates/proto/Cargo.toml
    printf '[package]\npublish = false\nname = "kubeclaw-store"\nversion = "9.9.9"\n' > crates/store/Cargo.toml
    printf '[package]\nname = "kubeclaw-conformance-channel"\nversion.workspace = true\n[dependencies]\nkubeclaw-proto = { path = "../../crates/proto", version = "0.1.0", default-features = false }\n' > conformance/channel/Cargo.toml
    printf '[package]\nname = "kubeclaw-capability-sdk"\nversion.workspace = true\n' > crates/capability-sdk/Cargo.toml
    printf '[package]\nname = "kubeclaw-channel-sdk"\nversion.workspace = true\n[dependencies]\nkubeclaw-proto = { path = "../proto", version = "0.1.0", default-features = false }\n' > crates/channel-sdk/Cargo.toml
    printf '[package]\nname = "kubeclaw-conformance-capability"\nversion.workspace = true\n[dependencies]\nkubeclaw-capability-sdk = { path = "../../crates/capability-sdk", version = "0.1.0", features = ["mint"] }\n' > conformance/capability/Cargo.toml
    printf '# Changelog\n\n## [0.1.0] - 2026-10-14\n\n### Added\n- first "release" with a \\ backslash\n- ctl: \ttab \r cr \001 soh\n\n## [0.0.1]\n- old\n' > CHANGELOG.md
    printf 'apiVersion: v2\nname: kubeclaw\nversion: "0.1.0"\nappVersion: "0.1.0"\n' > charts/kubeclaw/Chart.yaml
    cp "$SCRIPT_DIR/../../.gitignore" .gitignore   # the REAL ignore file, so dist/ handling is tested
    "$REAL_GIT" init -q -b main . && "$REAL_GIT" config user.email t@t && "$REAL_GIT" config user.name t
    "$REAL_GIT" add -A && "$REAL_GIT" commit -qm init
    "$REAL_GIT" init -q --bare "$C/remote.git"
    "$REAL_GIT" remote add forgejo "$C/remote.git"
    "$REAL_GIT" push -q forgejo main
  )
  mkdir -p "$C/docker"; printf '{"auths":{"forgejo.test":{}}}' > "$C/docker/config.json"
  printf 'machine forgejo.test login u password p\n' > "$C/netrc"
  : > "$C/log"; make_stubs "$C"
}

run_release_default_remote() { # like run_release, but RELEASE_REMOTE is unset: the script default applies
  OUT="$(cd "$C/work" && env -u RELEASE_REMOTE PATH="$C/bin:$PATH" STUB_LOG="$C/log" \
    RELEASE_FORGE_URL="${TEST_FORGE_URL:-https://forgejo.test}" RELEASE_REGISTRY_HOST=forgejo.test \
    NETRC="$C/netrc" DOCKER_CONFIG="$C/docker" RELEASE_PACKAGING_CMD=true RELEASE_VERIFY_CMD=true \
    bash scripts/release.sh "$@" 2>&1)"
  RC=$?
  ! grep -q STUB_VIOLATION "$C/log"; check "stubs saw no violation (--netrc-file, attachment=@)" "$?"
}

run_release() { # run_release ARGS... -> sets OUT, RC
  OUT="$(cd "$C/work" && env PATH="$C/bin:$PATH" STUB_LOG="$C/log" \
    RELEASE_FORGE_URL="${TEST_FORGE_URL:-https://forgejo.test}" RELEASE_REGISTRY_HOST=forgejo.test RELEASE_REMOTE=forgejo \
    NETRC="$C/netrc" DOCKER_CONFIG="$C/docker" RELEASE_PACKAGING_CMD=true RELEASE_VERIFY_CMD=true \
    bash scripts/release.sh "$@" 2>&1)"
  RC=$?
  ! grep -q STUB_VIOLATION "$C/log"; check "stubs saw no violation (--netrc-file, attachment=@)" "$?"
}

outward() { grep -Eq 'git push|git tag -a|-X POST|--request POST|--data|docker push|docker tag' "$C/log"; }   # 0 = something outward happened

# --- 1. dry run: no outward effect, artifacts written
make_case dry; run_release 0.1.0
check "dry run exits 0" "$RC"
outward; check "dry run issues no tag/push/POST/image push" "$((1 - $?))"   # outward must be nonzero
[ -s "$C/work/dist/kubeclaw-conformance-channel-v0.1.0-x86_64-linux-musl.sha256" ]; check "dry run writes the checksum" "$?"
[ -s "$C/work/dist/kubeclaw-conformance-capability-v0.1.0-x86_64-linux-musl.sha256" ]; check "dry run writes the capability kit checksum" "$?"
grep -q 'docker build .*--target conformance-capability' "$C/log"; check "dry run builds the capability kit image target" "$?"
grep -q 'cargo test .*kubeclaw-conformance-capability' "$C/log"; check "dry run tests the capability kit" "$?"
grep -q 'cargo test .*kubeclaw-capability-sdk' "$C/log" && grep -q 'cargo test .*kubeclaw-channel-sdk' "$C/log"; check "dry run tests both SDK crates" "$?"
grep -q 'cargo test .*--all-features' "$C/log"; check "dry run tests with --all-features (the gated SDK code)" "$?"
echo "$OUT" | grep -q 'packaging check (every publishable crate)'; check "dry run runs the packaging check for every publishable crate" "$?"
echo "$OUT" | grep -q 'Nothing was tagged, pushed or published'; check "dry run summary says nothing was published" "$?"
for a in kubeclaw-proto kubeclaw-capability-sdk kubeclaw-channel-sdk kubeclaw-conformance-channel kubeclaw-conformance-capability; do
  # the five-artifact sentence spans two lines: "The tag vX versions five artifacts together: ..." and its continuation
  echo "$OUT" | grep -A1 'versions five artifacts together' | grep -q -- "$a"; check "dry run summary names $a in the five-artifact line" "$?"
done
echo "$OUT" | grep -q 'tag, push the tag, forgejo release with both kits, images; no registry'; check "dry run summary lists the maintainer steps" "$?"
[ -s "$C/work/dist/RELEASE_NOTES-v0.1.0.md" ]; check "dry run writes release notes" "$?"
echo "$OUT" | grep -q -- '--publish'; check "dry run prints the publish command" "$?"
for n in broker coordinator operator; do
  grep -E "docker build .*--target $n( |\$)" "$C/log" | grep -q -- '--load'; check "dry run builds the $n core image with --load" "$?"
  grep -E "docker build .*--target $n( |\$)" "$C/log" | grep -q -- '--build-arg'; check "dry run passes no --build-arg for the $n image" "$((1 - $?))"
  echo "$OUT" | grep -q "kubeclaw-$n:0.1.0"; check "dry run summary lists kubeclaw-$n" "$?"
done
for n in broker coordinator; do
  grep -q "docker run --rm kubeclaw-$n:0.1.0 bogus-subcommand" "$C/log"; check "dry run smoke-checks kubeclaw-$n" "$?"
done
grep -q 'docker run --rm --entrypoint kubeclaw-store kubeclaw-operator:0.1.0 --help' "$C/log"; check "dry run smoke-checks the operator image" "$?"
bash "$C/work/scripts/release.sh" --help 2>&1 | grep -q RELEASE_REMOTE; check "usage mentions RELEASE_REMOTE" "$?"
bash "$C/work/scripts/release.sh" --help 2>&1 | grep -q 'default: origin'; check "usage names the origin default" "$?"

# --- 2. preflight failures abort before any outward action
expect_abort() { # DESC PATTERN  (uses $RC $OUT, $C)
  [ "$RC" != 0 ]; check "$1: exits non-zero" "$?"
  echo "$OUT" | grep -qi -- "$2"; check "$1: names the cause ($2)" "$?"
  outward; check "$1: nothing outward happened" "$((1 - $?))"
}
make_case dirty;   touch "$C/work/untracked.txt";                                  run_release 0.1.0 --publish; expect_abort "dirty tree" "not clean"
make_case tagged;  (cd "$C/work" && "$REAL_GIT" tag v0.1.0);                      run_release 0.1.0 --publish; expect_abort "tag exists" "already exists"
make_case ahead;   (cd "$C/work" && echo x > f && "$REAL_GIT" add f && "$REAL_GIT" commit -qm ahead); run_release 0.1.0 --publish; expect_abort "HEAD not on remote branch" "not contained"
make_case nonetrc; rm "$C/netrc";                                                  run_release 0.1.0 --publish; expect_abort "missing netrc entry" "netrc"
make_case nologin; printf '{}' > "$C/docker/config.json";                          run_release 0.1.0 --publish; expect_abort "no registry login" "docker login"
make_case unrel;   (cd "$C/work" && sed -i 's/^## \[0.1.0\] - 2026-10-14/## [0.1.0] - unreleased/' CHANGELOG.md && "$REAL_GIT" commit -qam unrel); run_release 0.1.0 --publish; expect_abort "CHANGELOG heading still 'unreleased'" "unreleased"
make_case nottag;  (cd "$C/work" && sed -i 's/^### Added/Not tagged yet: no tag exists.\n\n### Added/' CHANGELOG.md && "$REAL_GIT" commit -qam nottag); run_release 0.1.0 --publish; expect_abort "CHANGELOG still says 'Not tagged yet'" "Not tagged yet"
make_case unreldry; (cd "$C/work" && sed -i 's/^## \[0.1.0\] - 2026-10-14/## [0.1.0] - unreleased/' CHANGELOG.md && "$REAL_GIT" commit -qam unrel); run_release 0.1.0
check "dry run still works with an unreleased heading" "$RC"
make_case badver;  (cd "$C/work" && sed -i 's/^version = "0.1.0"/version = "0.2.0"/' Cargo.toml && "$REAL_GIT" commit -qam bump); run_release 0.1.0; expect_abort "version mismatch (workspace)" "workspace version"
make_case baddep;  (cd "$C/work" && sed -i 's/version = "0.1.0", default/version = "0.0.9", default/' conformance/channel/Cargo.toml && "$REAL_GIT" commit -qam dep); run_release 0.1.0; expect_abort "version mismatch (path dependency)" "conformance/channel/Cargo.toml"
make_case badsdk;  (cd "$C/work" && sed -i 's/version = "0.1.0", features/version = "0.0.9", features/' conformance/capability/Cargo.toml && "$REAL_GIT" commit -qam sdkdep); run_release 0.1.0; expect_abort "version mismatch (SDK path dependency)" "conformance/capability/Cargo.toml"
make_case sdknows; (cd "$C/work" && printf '[package]\nname = "kubeclaw-capability-sdk"\nversion = "0.1.0"\n' > crates/capability-sdk/Cargo.toml && "$REAL_GIT" commit -qam nows); run_release 0.1.0; expect_abort "SDK crate without version.workspace" "crates/capability-sdk/Cargo.toml"
make_case nolog;   (cd "$C/work" && sed -i 's/## \[0.1.0\]/## [0.1.1]/' CHANGELOG.md && "$REAL_GIT" commit -qam cl);    run_release 0.1.0; expect_abort "no changelog section" "CHANGELOG"
make_case badarg;                                                                   run_release 0.1 ; expect_abort "malformed VERSION" "X.Y.Z"
make_case http;   TEST_FORGE_URL=http://forgejo.test run_release 0.1.0; expect_abort "non-https forge URL" "https"
make_case smokex0; STUB_SMOKE_BAD=exit0 run_release 0.1.0; expect_abort "smoke: unknown subcommand exits 0" "kubeclaw-broker:0.1.0.*exited 0"
make_case smoketx; STUB_SMOKE_BAD=text run_release 0.1.0; expect_abort "smoke: wrong error text" "kubeclaw-broker:0.1.0.*unknown subcommand"
make_case smokeop; STUB_SMOKE_BAD=op run_release 0.1.0; expect_abort "smoke: operator kubeclaw-store fails" "kubeclaw-operator:0.1.0"
make_case chartver; (cd "$C/work" && sed -i 's/^version: "0.1.0"/version: "0.2.0"/' charts/kubeclaw/Chart.yaml && "$REAL_GIT" commit -qam chart); run_release 0.1.0; expect_abort "Chart.yaml version mismatch" "Chart.yaml"
make_case chartapp; (cd "$C/work" && sed -i 's/^appVersion: "0.1.0"/appVersion: "0.2.0"/' charts/kubeclaw/Chart.yaml && "$REAL_GIT" commit -qam chart); run_release 0.1.0; expect_abort "Chart.yaml appVersion mismatch" "Chart.yaml"
make_case nochart; (cd "$C/work" && "$REAL_GIT" rm -q -r charts && "$REAL_GIT" commit -qm nochart); run_release 0.1.0; expect_abort "Chart.yaml missing" "Chart.yaml is missing"

# a dynamically linked "static" binary aborts (even in --publish) before anything outward
make_case dynbin;  printf '#!/usr/bin/env bash\necho "\tlinux-vdso.so.1\n\tlibc.so.6 => /lib/libc.so.6"\n' > "$C/bin/ldd"; run_release 0.1.0 --publish; expect_abort "dynamically linked binary" "statically linked"

# real glibc output for non-PIE static is "not a dynamic executable": also accepted
make_case nonpie;  printf '#!/usr/bin/env bash\necho "\tnot a dynamic executable"\n' > "$C/bin/ldd"; run_release 0.1.0
check "non-PIE static (ldd: not a dynamic executable) passes" "$RC"
# a non-ELF file (script) must not pass as the static binary, even if ldd says static
make_case nonelf;  sed -i "s|printf '.177ELFbinary'|printf 'notelf'|" "$C/bin/docker"; run_release 0.1.0 --publish; expect_abort "non-ELF binary" "ELF"

# --- 3. happy-path --publish: A4 order
make_case pub; run_release 0.1.0 --publish
check "publish exits 0" "$RC"
line() { grep -n -- "$1" "$C/log" | head -1 | cut -d: -f1; }
t=$(line 'git tag -a v0.1.0'); p=$(line 'git push forgejo refs/tags/v0.1.0'); r=$(line 'POST.*/repos/mrmagooey/kubeclaw-core/releases$')
a=$(line 'assets?name=kubeclaw-conformance-channel-v0.1.0-x86_64-linux-musl$'); s=$(line 'assets?name=.*\.sha256'); i=$(line 'docker push forgejo.test/mrmagooey/kubeclaw-conformance-channel:0.1.0')
[ -n "$t" ] && [ -n "$p" ] && [ -n "$r" ] && [ -n "$a" ] && [ -n "$s" ] && [ -n "$i" ] \
  && [ "$t" -lt "$p" ] && [ "$p" -lt "$r" ] && [ "$r" -lt "$a" ] && [ "$a" -lt "$s" ] && [ "$s" -lt "$i" ]
check "publish order: tag, push tag, release, binary, checksum, image" "$?"
ca=$(line 'assets?name=kubeclaw-conformance-capability-v0.1.0-x86_64-linux-musl$'); cs=$(line 'assets?name=kubeclaw-conformance-capability-v0.1.0-x86_64-linux-musl.sha256'); ci=$(line 'docker push forgejo.test/mrmagooey/kubeclaw-conformance-capability:0.1.0')
[ -n "$ca" ] && [ -n "$cs" ] && [ -n "$ci" ] && [ "$r" -lt "$ca" ] && [ "$ca" -lt "$cs" ] && [ "$cs" -lt "$ci" ]
check "publish also uploads the capability kit binary + checksum and pushes its image" "$?"
for n in broker coordinator operator; do
  k=$(line "docker push forgejo.test/mrmagooey/kubeclaw-$n:0.1.0")
  [ -n "$k" ] && [ "$ci" -lt "$k" ]; check "publish pushes core image kubeclaw-$n after the capability image" "$?"
done
[ -f "$C/work/dist/release-body.json" ] && python3 -c 'import json,sys; b=json.load(open(sys.argv[1])); assert b["tag_name"]=="v0.1.0" and "backslash" in b["body"] and "\"release\"" in b["body"] and "\ttab \r cr \x01 soh" in b["body"]' "$C/work/dist/release-body.json"
check "release body is valid JSON (quotes, backslashes, tab, CR, SOH preserved)" "$?"
grep -q -- '--netrc-file' "$C/log"; check "forge calls use --netrc-file" "$?"
echo "$OUT" | grep -q 'verify-consumer.sh --tag v0.1.0'; check "publish prints next steps (external-network verify-consumer rerun)" "$?"

# --- 4. --resume does not re-tag
: > "$C/log"; run_release 0.1.0 --publish --resume
check "resume exits 0" "$RC"
grep -q 'git tag -a' "$C/log"; check "resume skips the tag" "$((1 - $?))"

# --- 5. dry run then --publish: dist/ must not dirty the tree (real .gitignore)
make_case dryfirst; run_release 0.1.0; run_release 0.1.0 --publish
check "dry run then --publish passes preflight (dist/ ignored)" "$RC"
echo "$OUT" | grep -q 'not clean'; check "no dirty-tree complaint after a dry run" "$((1 - $?))"

# --- 6. resume skip branches: everything already done -> nothing outward
done_state() { # publish once, put the tag on the (real) remote, empty the log
  make_case "$1"; run_release 0.1.0 --publish
  "$REAL_GIT" -C "$C/work" push -q forgejo refs/tags/v0.1.0; : > "$C/log"
}
BIN=kubeclaw-conformance-channel-v0.1.0-x86_64-linux-musl
CAP=kubeclaw-conformance-capability-v0.1.0-x86_64-linux-musl
done_state allskip
STUB_RELEASE_EXISTS=1 STUB_ASSETS="$BIN $BIN.sha256 $CAP $CAP.sha256" STUB_IMAGE_EXISTS=1 run_release 0.1.0 --publish --resume
check "resume with everything done exits 0" "$RC"
outward; check "resume with everything done: no tag/push/POST/image push" "$((1 - $?))"
for w in "release exists" "asset $BIN exists" "image exists" "core image kubeclaw-broker exists" "core image kubeclaw-coordinator exists" "core image kubeclaw-operator exists"; do echo "$OUT" | grep -q "$w"; check "resume skips: $w" "$?"; done

# only the binary was uploaded before the failure, same bytes -> upload only the checksum
done_state halfdone
STUB_RELEASE_EXISTS=1 STUB_ASSETS="$BIN $CAP $CAP.sha256" STUB_ASSET_CONTENT=$ELFC STUB_IMAGE_EXISTS=1 run_release 0.1.0 --publish --resume
check "resume uploads the missing checksum" "$RC"
grep -q "assets?name=$BIN.sha256" "$C/log"; check "checksum uploaded" "$?"
grep -q "assets?name=$BIN\$" "$C/log"; check "binary not re-uploaded" "$((1 - $?))"

# published binary differs from the rebuilt one -> refuse, never upload a lying checksum
done_state mismatch
STUB_RELEASE_EXISTS=1 STUB_ASSETS="$BIN $CAP $CAP.sha256" STUB_ASSET_CONTENT=DIFFERENT STUB_IMAGE_EXISTS=1 run_release 0.1.0 --publish --resume
[ "$RC" != 0 ]; check "binary mismatch on resume: exits non-zero" "$?"
echo "$OUT" | grep -q 'does not match'; check "binary mismatch on resume: says so" "$?"
grep -q "assets?name=.*sha256" "$C/log"; check "binary mismatch on resume: no checksum uploaded" "$((1 - $?))"

# remote tag at another commit under --resume
make_case remotetag
(cd "$C/work" && first=$("$REAL_GIT" rev-parse HEAD) && echo x > f && "$REAL_GIT" add f && "$REAL_GIT" commit -qm two \
  && "$REAL_GIT" push -q forgejo main && "$REAL_GIT" tag -a v0.1.0 -m t && "$REAL_GIT" push -q forgejo "$first:refs/tags/v0.1.0")
run_release 0.1.0 --publish --resume; expect_abort "remote tag elsewhere" "remote tag"

# --- 6b. the default remote is origin
make_case defremote; "$REAL_GIT" -C "$C/work" remote rename forgejo origin >/dev/null 2>&1
run_release_default_remote 0.1.0 --publish
check "default remote (origin) publish exits 0" "$RC"
grep -q 'git ls-remote --tags origin' "$C/log"; check "default remote: ls-remote uses origin" "$?"
grep -q 'git fetch -q origin main' "$C/log"; check "default remote: fetch uses origin main" "$?"
grep -q 'git push origin refs/tags/v0.1.0' "$C/log"; check "default remote: tag push uses origin" "$?"

# --- 7. failure handling: non-201, push failure, release probe error; each names the resume command
make_case post301; STUB_POST_STATUS=301 run_release 0.1.0 --publish
[ "$RC" != 0 ]; check "POST answering 301 fails the publish" "$?"
echo "$OUT" | grep -q 'expected HTTP 201, got 301'; check "301 is named" "$?"
echo "$OUT" | grep -q 'step 3/5'; check "failure names the step reached" "$?"
echo "$OUT" | grep -q 'release.sh 0.1.0 --publish --resume'; check "failure prints the exact resume command" "$?"
make_case pushfail; STUB_PUSH_FAIL=1 run_release 0.1.0 --publish
[ "$RC" != 0 ]; check "docker push failure fails the publish" "$?"
echo "$OUT" | grep -q 'step 5/5' && echo "$OUT" | grep -q 'release.sh 0.1.0 --publish --resume'; check "image failure names step 5/5 and the resume command" "$?"
make_case maniferr; STUB_MANIFEST_ERROR=1 run_release 0.1.0 --publish
[ "$RC" != 0 ]; check "a manifest inspect error that is not 'not found' fails the publish" "$?"
echo "$OUT" | grep -q 'not with .not found.'; check "the inspect error is named" "$?"
grep -q 'docker push' "$C/log"; check "no image is pushed after an inspect error" "$((1 - $?))"
make_case probe500; STUB_GET_STATUS=500 run_release 0.1.0 --publish
[ "$RC" != 0 ]; check "release probe answering 500 is not treated as absent" "$?"
echo "$OUT" | grep -q 'unexpected HTTP 500'; check "500 is named" "$?"
grep -q -- '-X POST' "$C/log"; check "no POST after an unexpected probe status" "$((1 - $?))"

[ "$FAILS" = 0 ] && echo "ALL PASSED" || { echo "$FAILS FAILED"; exit 1; }
