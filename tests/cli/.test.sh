#!/usr/bin/env bash
set -euo pipefail

#
# Smoke tests for the devenv CLI surface.
#

step() { echo; echo "── $* ──"; }
fail() { echo "✗ $*" >&2; exit 1; }

# Consume the complete output so matching cannot give the producer SIGPIPE
# under pipefail. Keep grep's exit status for the assertion.
matches() { grep "$@" >/dev/null; }

rm -f devenv.yaml

step "shell exports cmdline + task-defined env vars"
devenv shell -- env | matches DEVENV_CMDLINE
devenv shell -- env | matches "DEVENV_CLI_TEST_VAR=hello-from-task"

step "build + inspect a single package attribute"
devenv build languages.python.package

step "shell forwards arguments verbatim and to subdirs"
devenv shell ls -- -la | matches "\.test\.sh"
devenv shell ls ../ | matches "cli"

step "shell accepts command strings and literal arguments with or without --"
for separator in '' --; do
  shell_args=(shell)
  if [[ -n "$separator" ]]; then shell_args+=("$separator"); fi
  output=$(devenv "${shell_args[@]}" "printf '<%s>\\n' 'two words'")
  [[ "$output" == '<two words>' ]] \
    || fail "quoted shell command failed with separator '$separator'"
  output=$(devenv "${shell_args[@]}" "printf '<%s>\\n'" 'two words' '$HOME')
  [[ "$output" == $'<two words>\n<$HOME>' ]] \
    || fail "quoted shell command changed literal arguments with separator '$separator'"
  output=$(devenv "${shell_args[@]}" printf '<%s>\n' 'two words' '$HOME')
  [[ "$output" == $'<two words>\n<$HOME>' ]] \
    || fail "shell changed literal arguments with separator '$separator'"
  output=$(devenv "${shell_args[@]}" 'printf "<%s>\n" $# $1 "$1"' foo)
  [[ "$output" == $'<0>\n<>\n<foo>' ]] \
    || fail "quoted shell command saw positional parameters with separator '$separator'"
done

step "shell keeps commands and arguments out of the activation script"
devenv shell -- 'printf "%s" "devenv-cli-command-marker"' 'devenv-cli-argument-marker' >/dev/null
rc=0
grep -F -e 'devenv-cli-command-marker' -e 'devenv-cli-argument-marker' .devenv/shell-*.sh >/dev/null || rc=$?
[[ "$rc" == 1 ]] || fail "activation scripts contain command text or could not be read (grep exited $rc)"

step "shell passes unusual arguments literally"
output=$(devenv shell -- printf '<%s>\n' '' '$(echo no)' '`echo no`' '*' "it's" 'a\b' 'a"b' $'a\nb')
[[ "$output" == $'<>\n<$(echo no)>\n<`echo no`>\n<*>\n<it\'s>\n<a\\b>\n<a"b>\n<a\nb>' ]] \
  || fail "shell changed unusual arguments"

step "shell command strings see the activated environment"
output=$(devenv shell -- 'printf "<%s>\n" "$DEVENV_CLI_TEST_VAR" "$command"')
[[ "$output" == $'<hello-from-task>\n<env-command>' ]] \
  || fail "quoted shell command did not see the activated environment: $output"

step "shell forwards flags after -- and preserves the exit status"
output=$(devenv shell -- printf '%s\n' --help)
[[ "$output" == '--help' ]] || fail "shell consumed --help after --: $output"
output=$(devenv shell bash -- -c 'echo ok')
[[ "$output" == 'ok' ]] || fail "shell broke -- after the command: $output"
rc=0
devenv shell -- sh -c 'exit 3' || rc=$?
[[ "$rc" == 3 ]] || fail "shell did not preserve exit status 3, got $rc"

step "info/show surface enabled languages"
devenv info | matches "python3-"
devenv show | matches "python3-"

step "search returns packages and writes trace cache hits"
devenv search ncdu 2>&1 \
  | matches -E "Found [0-9]+ packages and [0-9]+ options for 'ncdu'"
RUST_LOG=trace devenv --verbose --trace-output file:search-trace.log \
  search '^ncdu$' 2>&1 \
  | matches -E "Found [0-9]+ packages and [0-9]+ options"
grep "cache hit" search-trace.log | matches optionsJSON \
  || fail "expected an optionsJSON cache hit in search-trace.log"
devenv search xyznonexistentpackagexyz 2>&1 \
  | matches -E "Found 0 packages and 0 options"

step "up fails when no processes are defined"
if devenv up; then fail "devenv up should fail without processes"; fi

step "unknown profile is reported clearly"
out=$(devenv --profile some-profile info 2>&1 || true)
echo "$out" | matches "Profile 'some-profile' not found" \
  || fail "expected 'Profile not found' error, got: $out"

step "--from loads an external project and ignores local devenv.nix"
from_test_dir="$(cd from-test && pwd)"
# from-test enables languages.rust, this project enables languages.python.
# Pulling rust-toolchain into the package list while dropping python3 proves
# we used the --from devenv.nix, not the local one.
for path in "path:$from_test_dir" "path:./from-test"; do
  out=$(devenv --from "$path" info)
  echo "$out" | matches "rust-toolchain" || fail "--from=$path missing rust toolchain"
  ! echo "$out" | matches "python3" || fail "--from=$path leaked local python3"
done

step "--from loads YAML imports from a fetched source"
fetched_source_repo="$(mktemp -d "${TMPDIR:-/tmp}/devenv-from-source.XXXXXX")"
fetched_source_remote="$(mktemp -d "${TMPDIR:-/tmp}/devenv-from-remote.XXXXXX")"
mkdir -p "$fetched_source_repo/configs/source/modules/marker"
cat > "$fetched_source_repo/configs/source/devenv.nix" <<'EOF'
{ ... }: { }
EOF
cat > "$fetched_source_repo/configs/source/devenv.yaml" <<'EOF'
imports:
  - ./modules/marker
EOF
cat > "$fetched_source_repo/configs/source/modules/marker/devenv.nix" <<'EOF'
{ ... }:
{
  env.FETCHED_FROM_YAML_IMPORT = "loaded-from-yaml-import";
}
EOF
git -C "$fetched_source_repo" init -q
git -C "$fetched_source_repo" config user.email "tests@devenv.sh"
git -C "$fetched_source_repo" config user.name "devenv tests"
git -C "$fetched_source_repo" config commit.gpgsign false
git -C "$fetched_source_repo" add .
git -C "$fetched_source_repo" commit -q -m "Add fetched source fixture"
git -C "$fetched_source_remote" init -q --bare
git -C "$fetched_source_repo" remote add origin "$fetched_source_remote"
git -C "$fetched_source_repo" push -q -u origin HEAD
fetched_source="git+file://$fetched_source_remote?dir=configs/source"

fetched_source_failures=0
if ! out=$(devenv --from "$fetched_source" shell -- sh -c 'printf %s "$FETCHED_FROM_YAML_IMPORT"') \
  || [[ "$out" != *"loaded-from-yaml-import"* ]]; then
  echo "direct fetched source did not load its YAML import" >&2
  fetched_source_failures=$((fetched_source_failures + 1))
fi

if out=$(devenv --from "$fetched_source" \
  --override-input from "$fetched_source" info 2>&1); then
  echo "fetched source accepted a from input override" >&2
  fetched_source_failures=$((fetched_source_failures + 1))
elif [[ "$out" != *"Input from does not exist so it can't be overridden."* ]]; then
  echo "fetched source returned an unexpected from input override error: $out" >&2
  fetched_source_failures=$((fetched_source_failures + 1))
fi

fetched_target="$(mktemp -d "${TMPDIR:-/tmp}/devenv-from-target.XXXXXX")"
pushd "$fetched_target" >/dev/null
mkdir fixture
cat > devenv.yaml <<'EOF'
inputs:
  fixture:
    url: path:./fixture
    flake: false
EOF
devenv --from "$fetched_source" allow
if ! out=$(devenv shell -- sh -c 'printf %s "$FETCHED_FROM_YAML_IMPORT"') \
  || [[ "$out" != *"loaded-from-yaml-import"* ]]; then
  echo "persisted fetched source did not load its YAML import" >&2
  fetched_source_failures=$((fetched_source_failures + 1))
fi
cat >> "$fetched_source_repo/configs/source/devenv.yaml" <<'EOF'
require_version: ">=999.0"
EOF
git -C "$fetched_source_repo" add configs/source/devenv.yaml
git -C "$fetched_source_repo" commit -q -m "Change fetched source fixture"
git -C "$fetched_source_repo" push -q
if ! devenv update fixture; then
  echo "updating another input refreshed the fetched source" >&2
  fetched_source_failures=$((fetched_source_failures + 1))
fi
devenv revoke
popd >/dev/null
rm -rf "$fetched_target" "$fetched_source_repo" "$fetched_source_remote"

(( fetched_source_failures == 0 )) \
  || fail "$fetched_source_failures fetched --from checks failed"

step "--from ignores the local devenv.local.nix"
mkdir -p test-local-override && pushd test-local-override >/dev/null
cat > devenv.nix <<'EOF'
{ ... }:
{
  processes.local-only.exec = "sleep 100";
}
EOF
# A local devenv.local.nix must not be merged into an external --from project.
# It references a process defined only by the local devenv.nix, so if it leaks
# into the external project the eval fails on an undefined `exec`.
cat > devenv.local.nix <<'EOF'
{ ... }:
{
  processes.local-only.process-compose.disabled = true;
}
EOF
out=$(devenv --from "path:$from_test_dir" info) \
  || fail "--from failed with a local devenv.local.nix present"
echo "$out" | matches "rust-toolchain" \
  || fail "--from=$from_test_dir missing rust toolchain"
popd >/dev/null
rm -rf test-local-override

step "--from works in a directory without devenv.nix"
mkdir -p test-from-only && pushd test-from-only >/dev/null
out=$(devenv --from "path:$from_test_dir" info)
echo "$out" | matches "rust-toolchain" || fail "--from didn't load remote project"
popd >/dev/null
rm -rf test-from-only

step "-O packages:pkgs appends ad-hoc packages"
devenv -O packages:pkgs "hello" shell -- hello | matches "Hello, world"

step "gc leaves the current directory and project lock untouched"
(
  gc_dir=$(mktemp -d)
  trap 'rm -rf "$gc_dir"' EXIT
  export DEVENV_HOME="$gc_dir/devenv-home"
  # Nix rejects symlinked store parents, including /tmp on macOS.
  gc_store_root="$(cd "$gc_dir" && pwd -P)/store"
  gc_args=(--nix-option store "local?root=$gc_store_root" gc)

  mkdir -p "$gc_dir/empty" "$gc_dir/project" "$DEVENV_HOME/gc"
  ln -s "$gc_dir/missing" "$DEVENV_HOME/gc/stale"
  cd "$gc_dir/empty"
  devenv "${gc_args[@]}"
  [[ -z "$(ls -A)" ]] || fail "gc wrote files in an empty directory"
  [[ ! -L "$DEVENV_HOME/gc/stale" ]] || fail "gc left a stale global root"

  cd "$gc_dir/project"
  printf '{}\n' > devenv.nix
  printf '{"nodes":{"root":{}},"root":"root","version":7}\n' > "$gc_dir/expected.lock"
  cp "$gc_dir/expected.lock" devenv.lock
  devenv "${gc_args[@]}"
  cmp -s devenv.lock "$gc_dir/expected.lock" || fail "gc changed the project lock"
  [[ ! -e .devenv ]] || fail "gc created a project state directory"
)

# Containers are Linux-only.
if [[ "$(uname)" == "Linux" ]]; then
  step "container build fails without required inputs, then succeeds"
  if devenv container build shell; then fail "container build should fail without inputs"; fi
  devenv inputs add mk-shell-bin github:rrbutani/nix-mk-shell-bin --follows nixpkgs
  devenv inputs add nix2container github:nlewo/nix2container --follows nixpkgs
  devenv container build shell | matches image-shell.json
  devenv gc
fi
