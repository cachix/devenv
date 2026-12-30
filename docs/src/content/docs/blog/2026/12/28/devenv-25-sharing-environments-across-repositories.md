---
title: "devenv 2.5: Sharing environments across repositories"
date: 2026-12-28
draft: false
authors:
  - name: "Domen Kožar"
    picture: "https://github.com/domenkozar.png"
    url: "https://github.com/domenkozar"
---

[devenv 2.5](https://github.com/cachix/devenv/releases/tag/v2.5.0) loads both
`devenv.nix` and `devenv.yaml` when you import a directory from another repository
([#2205](https://github.com/cachix/devenv/issues/2205)).

This extends the [local imports introduced in 1.10](/blog/2025/10/07/devenv-110-monorepo-nix-support-with-devenvyaml-imports/#devenvyaml-imports)
to remote inputs. You can now declare dependencies once in the shared
environment. Each project pins them in its own `devenv.lock`.

This release also includes [64 bug fixes](#bug-fixes).

## Importing a shared environment

To try it out, import the [Terraform example](https://github.com/cachix/devenv/tree/v2.5.0/examples/terraform)
from the devenv repository.

```yaml title="devenv.yaml"
inputs:
  nixpkgs:
    url: github:cachix/devenv-nixpkgs/rolling
  shared:
    url: github:cachix/devenv
    flake: false

imports:
  - shared/examples/terraform
```

The example pins Terraform in `devenv.nix`.

```nix title="examples/terraform/devenv.nix"
{ pkgs, ... }:

{
  languages.terraform = {
    enable = true;
    version = "1.8.4";
  };
}
```

Selecting a specific version requires the `nixpkgs-terraform` input.
devenv now picks it up from the same directory.

```yaml title="examples/terraform/devenv.yaml"
inputs:
  nixpkgs-terraform:
    url: github:stackbuilders/nixpkgs-terraform
```

Run `devenv shell -- terraform --version` in your project to check the version.

devenv follows nested imports and resolves relative paths, including
`path:` inputs, from the directory containing the imported `devenv.yaml`.

## Updating shared environments

```sh
devenv update shared
git diff -- devenv.lock
```

`devenv update shared` now reads the new revision's `devenv.yaml` and locks
any inputs it adds or changes in the same run. If an import fails, your
existing lock file stays intact.

Your project's input declarations take precedence. If both environments
declare `nixpkgs`, devenv reuses your project's pin.

See [composing environments](/composing-using-imports/#sharing-configuration-from-another-repository)
for details.

## Git configuration

You can now configure Git in `devenv.nix` with [`git.config` and `git.attributes`](/git/).

```nix title="devenv.nix"
{
  git.config.diff.algorithm = "histogram";
  changelog-merge.enable = true;
  git.attributes = [ "docs/CHANGES.md merge=changelog-merge" ];
}
```

These settings apply to Git commands inside the environment and leave your
Git configuration files untouched.

[changelog-merge](/blog/2026/10/28/keep-the-changelog-avoid-the-conflicts/)
keeps independent changelog entries from both branches when merging.
It handles `CHANGELOG.md` by default. The additional attribute enables it
for `docs/CHANGES.md` as well.

For syntax-aware merges, enable [Mergiraf](/git/#mergiraf) with
`mergiraf.enable = true;`.

## And more

- [Machines](/machines/#use-an-existing-configuration) can now use existing NixOS, nix-darwin and Home Manager configurations from your flake.
- With [SecretSpec](/integrations/secretspec/#shell-output-redaction) enabled, the default interactive `devenv shell` masks exact secret values in terminal output and scrollback.
- We've added support for Ada, assembly, CoffeeScript, D, Groovy, Rocq, Verilog and VHDL.
- Run Ollama locally with `services.ollama.enable = true;`.

## Upgrading from 2.4

devenv once again evaluates projects in pure mode by default. If your
`devenv.nix` uses `builtins.currentSystem`, switch to
`pkgs.stdenv.hostPlatform.system`. In pure mode, `builtins.currentTime` is
unavailable and `builtins.getEnv` returns an empty string for environment
variables from your shell.

If you need [impure evaluation](/files-and-variables/), set `impure: true` in
`devenv.yaml` or pass `--impure` for one command.

## Bug fixes

<details>
<summary>Shell activation and hot reload (10)</summary>

- Auto-activation keeps you in the subdirectory you entered with `cd` ([#3041](https://github.com/cachix/devenv/issues/3041)).
- When you start `devenv shell` in a subdirectory, `enterShell` runs from the project root first. Relative paths in setup commands now work from any subdirectory.
- When you `cd` directly between devenv projects, the new shell starts without waiting for you to press Enter ([#3129](https://github.com/cachix/devenv/issues/3129)).
- Zsh shows shell output even when prompt initialization redirects terminal I/O, as Powerlevel10k's instant prompt does ([#3430](https://github.com/cachix/devenv/issues/3430)).
- Fish auto-activation no longer hangs when shell functions wrap `env`, `cat`, `rm` or `devenv` ([#3222](https://github.com/cachix/devenv/issues/3222)).
- Tasks that re-export `PATH`, such as Python virtual environment activation, preserve directories with spaces and no longer trigger Bash export errors ([#3165](https://github.com/cachix/devenv/issues/3165)).
- Nushell hot reload preserves structured environment variables and removes variables that disappeared from the configuration ([#3230](https://github.com/cachix/devenv/issues/3230)).
- Files generated under `.devenv/` no longer cause endless shell reloads or rebuilds on every run for configurations that read the project directory. Changes under `.devenv/state/` still trigger a reload.
- On macOS, devenv rescans watched files after FSEvents drops notifications and keeps the existing event stream open ([#3403](https://github.com/cachix/devenv/issues/3403)).
- If the file watcher can't start, for example when Linux reaches its inotify limit, the shell opens with hot reload disabled ([#3281](https://github.com/cachix/devenv/issues/3281)).

</details>

<details>
<summary>Shell startup and the terminal (8)</summary>

- devenv rebuilds a corrupt evaluation cache and tells you which file it replaced, fixing repeated slow shell starts ([#3468](https://github.com/cachix/devenv/issues/3468)).
- Repeated calls to `devenv shell -- <command>` reuse the same shell script when the environment hasn't changed ([#3470](https://github.com/cachix/devenv/issues/3470)).
- `devenv shell` works again with modules pinned before 2.4, including projects with dotenv disabled ([#3384](https://github.com/cachix/devenv/issues/3384)).
- Terminals that ignore keyboard capability queries no longer delay startup by two seconds, including during direnv activation. `direnv-export` and `print-dev-env` still show interactive progress ([#3169](https://github.com/cachix/devenv/issues/3169)).
- The shell delivers terminal replies in order, fixing color detection in commands such as `gh`.
- Shell shortcuts work when programs such as fish 4 or Claude Code enable the kitty keyboard protocol or xterm's `modifyOtherKeys` ([#3294](https://github.com/cachix/devenv/issues/3294)).
- Tasks restore terminal settings on exit, even when killed, so subsequent output stays aligned ([#3292](https://github.com/cachix/devenv/issues/3292)).
- The TUI lists all prerequisites for processes with more than five. Failed prerequisites and their errors stay visible even if several processes share them or you hide stopped processes ([#3017](https://github.com/cachix/devenv/issues/3017)).

</details>

<details>
<summary>Nix, inputs and lock files (8)</summary>

- Pure evaluation is again the default, and `--no-impure` overrides the project setting ([#3457](https://github.com/cachix/devenv/issues/3457)).
- `devenv.yaml` now applies input overrides nested more than one level deep ([#3378](https://github.com/cachix/devenv/issues/3378)).
- Remote `--from` sources load YAML settings, local overrides and nested imports alongside Nix modules. Relative input overrides in the target's `devenv.local.yaml` resolve from the target directory.
- Remote YAML imports work on the first fetch. A `follows` declaration in the root project can reference an input from imported YAML.
- When discovering remote YAML imports, devenv resolves the project's relative local inputs from the project directory.
- If a locked input has complete source metadata, `devenv shell` can reuse it from the Nix store or a binary cache even when the original remote is offline ([#3244](https://github.com/cachix/devenv/pull/3244)).
- `devenv inputs add` preserves YAML comments, formatting and key order, and leaves imported and local inputs out of the project's `devenv.yaml` ([#3268](https://github.com/cachix/devenv/issues/3268)).
- The bundled Nix 2.36.1 includes upstream security fixes and addresses stalled downloads and missing paths in binary caches ([#3287](https://github.com/cachix/devenv/issues/3287)).

</details>

<details>
<summary>Processes and the proxy (9)</summary>

- Concurrent `devenv up` commands no longer start duplicate native managers or lose proxy routes. You can cancel a second command while it waits.
- Concurrent status checks keep track of the process manager as it starts.
- `devenv up -d` makes the manager available as soon as it schedules processes. HTTPS routes survive slow service startup ([#3216](https://github.com/cachix/devenv/issues/3216)).
- On macOS, `devenv processes` still finds long-running detached managers after the system cleans up `/tmp` ([#3316](https://github.com/cachix/devenv/issues/3316)).
- You can restart a process immediately after stopping it without the previous instance blocking the restart.
- Starting a process on demand also starts enabled dependencies that have never run. Explicitly stopped and disabled dependencies stay off ([#3229](https://github.com/cachix/devenv/issues/3229)).
- `devenv up` and `devenv test` defer prerequisites for processes with `start.enable = false` until you start the process or an enabled process needs it ([#3272](https://github.com/cachix/devenv/issues/3272)).
- `devenv up` honors process-compose and Overmind detach flags in `process.manager.args`. `devenv down` can still stop the services, and foreground launches report the manager's exit status.
- The process proxy no longer crashes while accepting connections with newer versions of Tokio.

</details>

<details>
<summary>Tasks, tests and port allocation (8)</summary>

- `devenv tasks run` reuses the running native manager and waits for dependencies, avoiding duplicate services and repeated setup ([#3137](https://github.com/cachix/devenv/issues/3137)).
- `devenv tasks run` picks a free port when a dependency's default port is busy and leaves unrelated services' ports alone ([#3343](https://github.com/cachix/devenv/issues/3343)).
- Projects running `devenv up`, `devenv test` or `devenv tasks run` can no longer claim the same port while a service waits for its dependencies.
- Cancelling a task stops status checks and waits for nested commands to exit ([#3251](https://github.com/cachix/devenv/issues/3251)).
- devenv rejects task names containing `::`. Previously, you could define a task like `foo::bar` but couldn't run it by name ([#3227](https://github.com/cachix/devenv/issues/3227)).
- With the native manager, `devenv test` reports dependencies on processes with `start.enable = false` before starting services, avoiding an indefinite wait ([#3215](https://github.com/cachix/devenv/issues/3215)).
- `devenv test` fails if a native process keeps crashing even when the test script passes. After a failure, a worker without a readiness probe or watchdog must stay up for one second and avoid another crash during teardown ([#3168](https://github.com/cachix/devenv/issues/3168)).
- `devenv test` honors `strict_ports: true` and fails on a port conflict, just like `devenv up` ([#3163](https://github.com/cachix/devenv/issues/3163)).

</details>

<details>
<summary>Databases and other services (4)</summary>

- PostgreSQL stops its temporary server if setup is interrupted and reports incomplete initialization on the next start ([#3440](https://github.com/cachix/devenv/issues/3440)).
- PostgreSQL waits for `pg_isready` to succeed before reporting that it's ready ([#3441](https://github.com/cachix/devenv/issues/3441)).
- Both `devenv up` and `devenv up mysql` create the configured MySQL databases and users ([#2843](https://github.com/cachix/devenv/issues/2843)).
- ClickHouse supervision works again on macOS. Mailpit and Traffic Server use startup commands compatible with newer releases.

</details>

<details>
<summary>Languages and toolchains (8)</summary>

- JavaScript projects can find executables in `node_modules/.bin` from subdirectories ([#3278](https://github.com/cachix/devenv/issues/3278)).
- Automatic pnpm installs no longer wait for input, and concurrent npm installs no longer corrupt `node_modules`.
- Python environments rerun `uv sync` when `uv.lock` changes.
- Rust uses standard library sources from the selected compiler. `rust-analyzer` also works with a minimal toolchain.
- LLD, Mold and Wild settings apply only to the Rust host target and preserve project `rustflags`, fixing cross-compilation to WebAssembly and other targets. Wild also works on stable Rust on ARM64 Linux.
- Elixir environments include the matching Erlang runtime and its command-line tools ([#3206](https://github.com/cachix/devenv/issues/3206)).
- Haskell environments on nixos-26.11 support GHC versions with date suffixes such as `9.12.4.20261102`.
- OpenTofu uses `tofu-ls` as its default language server ([#3205](https://github.com/cachix/devenv/issues/3205)).

</details>

<details>
<summary>SecretSpec, Machines and containers (5)</summary>

- SecretSpec keeps `as_path` files in memory-backed storage on Linux and macOS and releases them when the consumer exits, even after `SIGKILL`. Unsupported platforms report an error.
- `as_path` files remain available to detached processes under external managers such as process-compose. During `devenv test`, they stay readable until the tests finish even if the manager exits first.
- Machine metadata loads correctly when encryption key paths or extra file destinations contain dots, such as `/tmp/luks.key` ([#3277](https://github.com/cachix/devenv/issues/3277)).
- `devenv machines install` no longer hangs while uploading store paths without a pre-existing SSH connection ([#3254](https://github.com/cachix/devenv/issues/3254)).
- `devenv container copy` preserves arguments containing spaces, including registry credentials ([#3474](https://github.com/cachix/devenv/issues/3474)).

</details>

<details>
<summary>Git hooks, project files and source builds (4)</summary>

- Hook installation works with Git 2.54 and newer when prek registers hooks in Git configuration. Shared hooks find the right configuration in linked worktrees and subdirectories ([#3472](https://github.com/cachix/devenv/issues/3472)).
- Links to managed directories update when their source changes.
- `devenv gc` no longer creates a project lock file or `.devenv` directory in the current directory ([#3426](https://github.com/cachix/devenv/issues/3426)).
- devenv builds with Meson 1.12 again. Linux builds include missing syscall declarations for static binaries and fix linker errors caused by malformed Ghostty compiler runtime objects.

</details>

See the full [2.5.0 changelog](https://github.com/cachix/devenv/blob/v2.5.0/CHANGELOG.md#250-2026-12-28).

[Open an issue](https://github.com/cachix/devenv/issues) or join us on
[Discord](https://discord.gg/naMgvexb6q) with feedback.

Domen
