#!/usr/bin/env bash
set -euo pipefail

# The test runner's `devenv` wrapper always overrides the module input to the
# checkout under test. This regression needs the pinned input from devenv.lock.
devenv_run_tests=$(type -P devenv-run-tests)
devenv_bin="$(dirname "$devenv_run_tests")/devenv"

"$devenv_bin" shell -- true

# A disabled dotenv integration still watches its default file for the hint.
grep -Fx "$PWD/.env" .devenv/input-paths.txt
