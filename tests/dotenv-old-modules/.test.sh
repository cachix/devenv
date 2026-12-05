#!/usr/bin/env bash
set -euo pipefail

# The test runner's `devenv` wrapper always overrides the module input to the
# checkout under test. This regression needs the pinned input from devenv.yaml.
devenv_run_tests=$(type -P devenv-run-tests)
devenv_bin="$(dirname "$devenv_run_tests")/devenv"

"$devenv_bin" shell -- true

grep -F '"rev": "468f6618572d1ce1692365a37420ad929d75e250"' devenv.lock

# A disabled dotenv integration still watches its default file for the hint.
grep -Fx "$PWD/.env" .devenv/input-paths.txt
