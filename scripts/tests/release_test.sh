#!/usr/bin/env bash
# scripts/tests/release_test.sh - unit test for scripts/release.sh (spec §8.1).
# Runs release.sh in a fixture git repo with git/curl/docker/cargo/ldd replaced by stubs that log
# their argv. Asserts that nothing outward happens in a dry run or after a failed preflight.
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REAL_GIT="$(command -v git)"; export REAL_GIT
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
FAILS=0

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
echo "curl $*" >> "$STUB_LOG"
case "$*" in
  *'%{http_code}'*) printf 404 ;;
  *'/releases/tags/'*) printf '{"id":7,"name":"KubeClaw"}' ;;
esac
exit 0
SH
  cat > "$b/docker" <<'SH'
#!/usr/bin/env bash
echo "docker $*" >> "$STUB_LOG"
case "$1" in
  create) echo cid123 ;;
  cp) printf 'binary' > "$3" ;;
  manifest) exit 1 ;;
esac
exit 0
SH
  printf '#!/usr/bin/env bash\necho "cargo $*" >> "$STUB_LOG"\n' > "$b/cargo"
  printf '#!/usr/bin/env bash\necho "\tnot a dynamic executable"\n' > "$b/ldd"
  chmod +x "$b"/*
}

make_case() { # $1 = name -> sets C (case dir); builds fixture repo + bare remote
  C="$T/$1"; mkdir -p "$C/work/scripts" "$C/work/crates/proto" "$C/work/crates/store" "$C/work/conformance/channel"
  cp "$SCRIPT_DIR/../release.sh" "$C/work/scripts/release.sh"
  (
    cd "$C/work"
    printf '[workspace]\nmembers = []\n[workspace.package]\nversion = "0.1.0"\n' > Cargo.toml
    printf '[package]\nname = "kubeclaw-proto"\nversion.workspace = true\n' > crates/proto/Cargo.toml
    printf '[package]\npublish = false\nname = "kubeclaw-store"\nversion = "9.9.9"\n' > crates/store/Cargo.toml
    printf '[package]\nname = "kubeclaw-conformance-channel"\nversion.workspace = true\n[dependencies]\nkubeclaw-proto = { path = "../../crates/proto", version = "0.1.0", default-features = false }\n' > conformance/channel/Cargo.toml
    printf '# Changelog\n\n## [0.1.0] - 2026-10-14\n\n### Added\n- first "release" with a \\ backslash\n\n## [0.0.1]\n- old\n' > CHANGELOG.md
    printf 'dist/\n' > .gitignore
    "$REAL_GIT" init -q -b v2 . && "$REAL_GIT" config user.email t@t && "$REAL_GIT" config user.name t
    "$REAL_GIT" add -A && "$REAL_GIT" commit -qm init
    "$REAL_GIT" init -q --bare "$C/remote.git"
    "$REAL_GIT" remote add forgejo "$C/remote.git"
    "$REAL_GIT" push -q forgejo v2
  )
  mkdir -p "$C/docker"; printf '{"auths":{"forgejo.test":{}}}' > "$C/docker/config.json"
  printf 'machine forgejo.test login u password p\n' > "$C/netrc"
  : > "$C/log"; make_stubs "$C"
}

run_release() { # run_release ARGS... -> sets OUT, RC
  OUT="$(cd "$C/work" && env PATH="$C/bin:$PATH" STUB_LOG="$C/log" \
    RELEASE_FORGE_URL=https://forgejo.test RELEASE_REGISTRY_HOST=forgejo.test RELEASE_REMOTE=forgejo \
    NETRC="$C/netrc" DOCKER_CONFIG="$C/docker" RELEASE_PACKAGING_CMD=true RELEASE_VERIFY_CMD=true \
    bash scripts/release.sh "$@" 2>&1)"
  RC=$?
}

outward() { grep -Eq 'git push|git tag -a|-X POST|docker push|docker tag' "$C/log"; }   # 0 = something outward happened

# --- 1. dry run: no outward effect, artifacts written
make_case dry; run_release 0.1.0
check "dry run exits 0" "$RC"
outward; check "dry run issues no tag/push/POST/image push" "$((1 - $?))"   # outward must be nonzero
[ -s "$C/work/dist/kubeclaw-conformance-channel-v0.1.0-x86_64-linux-musl.sha256" ]; check "dry run writes the checksum" "$?"
[ -s "$C/work/dist/RELEASE_NOTES-v0.1.0.md" ]; check "dry run writes release notes" "$?"
echo "$OUT" | grep -q -- '--publish'; check "dry run prints the publish command" "$?"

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
make_case badver;  (cd "$C/work" && sed -i 's/^version = "0.1.0"/version = "0.2.0"/' Cargo.toml && "$REAL_GIT" commit -qam bump); run_release 0.1.0; expect_abort "version mismatch (workspace)" "workspace version"
make_case baddep;  (cd "$C/work" && sed -i 's/version = "0.1.0", default/version = "0.0.9", default/' conformance/channel/Cargo.toml && "$REAL_GIT" commit -qam dep); run_release 0.1.0; expect_abort "version mismatch (path dependency)" "conformance/channel/Cargo.toml"
make_case nolog;   (cd "$C/work" && sed -i 's/## \[0.1.0\]/## [0.1.1]/' CHANGELOG.md && "$REAL_GIT" commit -qam cl);    run_release 0.1.0; expect_abort "no changelog section" "CHANGELOG"
make_case badarg;                                                                   run_release 0.1 ; expect_abort "malformed VERSION" "X.Y.Z"
# a dynamically linked "static" binary aborts (even in --publish) before anything outward
make_case dynbin;  printf '#!/usr/bin/env bash\necho "\tlinux-vdso.so.1\n\tlibc.so.6 => /lib/libc.so.6"\n' > "$C/bin/ldd"; run_release 0.1.0 --publish; expect_abort "dynamically linked binary" "statically linked"

# --- 3. happy-path --publish: A4 order
make_case pub; run_release 0.1.0 --publish
check "publish exits 0" "$RC"
line() { grep -n -- "$1" "$C/log" | head -1 | cut -d: -f1; }
t=$(line 'git tag -a v0.1.0'); p=$(line 'git push forgejo refs/tags/v0.1.0'); r=$(line 'POST.*/repos/mrmagooey/kubeclaw-core/releases$')
a=$(line 'assets?name=kubeclaw-conformance-channel-v0.1.0-x86_64-linux-musl$'); s=$(line 'assets?name=.*\.sha256'); i=$(line 'docker push forgejo.test/mrmagooey/kubeclaw-conformance-channel:0.1.0')
[ -n "$t" ] && [ -n "$p" ] && [ -n "$r" ] && [ -n "$a" ] && [ -n "$s" ] && [ -n "$i" ] \
  && [ "$t" -lt "$p" ] && [ "$p" -lt "$r" ] && [ "$r" -lt "$a" ] && [ "$a" -lt "$s" ] && [ "$s" -lt "$i" ]
check "publish order: tag, push tag, release, binary, checksum, image" "$?"
[ -f "$C/work/dist/release-body.json" ] && python3 -c 'import json,sys; b=json.load(open(sys.argv[1])); assert b["tag_name"]=="v0.1.0" and "backslash" in b["body"] and "\"release\"" in b["body"]' "$C/work/dist/release-body.json"
check "release body is valid JSON with quotes and backslashes preserved" "$?"

# --- 4. --resume does not re-tag
: > "$C/log"; run_release 0.1.0 --publish --resume
check "resume exits 0" "$RC"
grep -q 'git tag -a' "$C/log"; check "resume skips the tag" "$((1 - $?))"

[ "$FAILS" = 0 ] && echo "ALL PASSED" || { echo "$FAILS FAILED"; exit 1; }
