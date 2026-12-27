#!/usr/bin/env bash
set -euo pipefail

export DEVENV_PURITY_PROBE=visible

check_mode() {
  local expected=$1
  shift
  devenv "$@" eval env.HAS_SYSTEM env.HAS_TIME env.PROBE env.LOCAL |
    jq -e --arg expected "$expected" '
      .["env.LOCAL"] == "local" and
      .["env.HAS_SYSTEM"] == $expected and
      .["env.HAS_TIME"] == $expected and
      .["env.PROBE"] == (if $expected == "yes" then "visible" else "" end)
    '
}

# Keep the cache warm across mode changes.
check_mode no
check_mode yes --impure
check_mode yes --nix-option pure-eval false
check_mode no
check_mode no --impure --nix-option pure-eval true

echo 'impure: true' > devenv.local.yaml
check_mode yes
check_mode no --no-impure

# Local inputs are live, but remote inputs must still be locked.
cat > devenv.local.nix <<'NIX'
{
  env.REMOTE = (builtins.fetchTree {
    type = "git";
    url = "https://example.invalid/repo";
  }).outPath;
}
NIX
if devenv --offline --no-impure eval env.REMOTE > remote.log 2>&1; then
  echo "unexpectedly accepted an unlocked remote input"
  exit 1
fi
grep -F "doesn't fetch unlocked input" remote.log || { cat remote.log; exit 1; }
