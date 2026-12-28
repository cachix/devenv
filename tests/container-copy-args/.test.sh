#!/usr/bin/env bash
# Regression test for container copyScript argument quoting (issue #3474).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/skopeo-pkg/bin"
cat > "$work/skopeo-pkg/bin/skopeo" <<'EOF'
#!/usr/bin/env bash
printf '%s\0' "$@" > "$SKOPEO_ARGS_FILE"
EOF
chmod +x "$work/skopeo-pkg/bin/skopeo"

eval_copy_script() {
  local default_copy_args=$1
  nix-instantiate --eval --strict --raw --expr "
    let
      mod = import ${root}/src/modules/containers.nix {
        self = ${root};
        pkgs = {
          stdenv.system = \"x86_64-linux\";
          bashInteractive = \"/usr\";
          envsubst = \"/usr\";
          jq = \"/usr\";
          docker-client = \"/usr\";
          writeScript = _: s: s;
          writeShellScript = _: s: s;
        };
        lib = {
          types = {
            submodule = f: f;
            attrsOf = x: x;
            nullOr = x: x;
            str = null;
            package = null;
            either = _: _: null;
            path = null;
            listOf = _: null;
            oneOf = _: null;
            anything = null;
            bool = null;
          };
          mkOption = x: x;
          mkIf = _: x: x;
          mkDefault = x: x;
          mkOverride = _: x: x;
          mkForce = x: x;
          mkMerge = x: x;
          literalExpression = x: x;
          optionalAttrs = _: x: x;
          mapAttrsToList = _: _: [];
          mapAttrs = f: builtins.mapAttrs f;
          modules.defaultOverridePriority = 100;
        };
        config = {
          name = \"p\";
          shell = \"/bin/sh\";
          env = {};
          container.isBuilding = false;
          devenv.tmpdir = \"/tmp\";
          procfileScript = \"/bin/true\";
          containers = {};
          lib.getInputs = _: {
            nix2container.packages.x86_64-linux = {
              skopeo-nix2container = \"${work}/skopeo-pkg\";
              nix2container = {
                buildImage = _: null;
                buildLayer = _: null;
              };
            };
            mk-shell-bin.lib.mkShellBin = _: {
              envScript = \"/dev/null\";
            };
          };
        };
      };
    in
      (mod.options.containers.type {
        name = \"app\";
        config = {
          name = \"app\";
          version = \"latest\";
          registry = \"docker://r/\";
          defaultCopyArgs = ${default_copy_args};
        };
      }).options.copyScript.default
  "
}

format_args() {
  local out="["
  local first=1
  local arg
  for arg in "$@"; do
    if [[ $first -eq 0 ]]; then
      out+=", "
    fi
    out+="'$arg'"
    first=0
  done
  out+="]"
  printf '%s' "$out"
}

failures=0

run_case() {
  local name=$1
  local default_copy_args=$2
  local expected_count=$3
  shift 3
  local expected=("${@:1:$expected_count}")
  shift "$expected_count"
  local cli_args=("$@")

  local script
  script=$(eval_copy_script "$default_copy_args")

  export SKOPEO_ARGS_FILE="$work/args-${name}.bin"
  rm -f "$SKOPEO_ARGS_FILE"
  bash -s -- /tmp/spec false "${cli_args[@]}" <<< "$script" >/dev/null

  local actual=()
  if [[ -f "$SKOPEO_ARGS_FILE" ]]; then
    while IFS= read -r -d '' arg; do
      actual+=("$arg")
    done < "$SKOPEO_ARGS_FILE"
  fi

  local match=1
  if [[ ${#actual[@]} -ne ${#expected[@]} ]]; then
    match=0
  else
    local i
    for ((i = 0; i < ${#expected[@]}; i++)); do
      if [[ "${actual[$i]}" != "${expected[$i]}" ]]; then
        match=0
        break
      fi
    done
  fi

  if [[ $match -eq 1 ]]; then
    echo "PASS ${name}: $(format_args "${actual[@]}")"
  else
    echo "FAIL ${name}: expected $(format_args "${expected[@]}"), got $(format_args "${actual[@]}")"
    failures=$((failures + 1))
  fi
}

run_case "defaultCopyArgs-space" \
  '[ "--dest-creds" "x:\"$(echo FlyV1 tok)\"" ]' \
  6 \
  "--insecure-policy" "copy" "nix:/tmp/spec" "docker://r/app:latest" "--dest-creds" "x:FlyV1 tok"

run_case "cli-copy-args-space" \
  '[]' \
  6 \
  "--insecure-policy" "copy" "nix:/tmp/spec" "docker://r/app:latest" "--dest-creds" "x:FlyV1 tok" \
  "--dest-creds" "x:FlyV1 tok"

run_case "empty-args" \
  '[]' \
  4 \
  "--insecure-policy" "copy" "nix:/tmp/spec" "docker://r/app:latest"

exit "$failures"
