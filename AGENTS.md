# AGENTS.md

When creating git commits, add a `CHANGELOG.md` entry. Skip entries for changes
under `src/modules/` and `docs/`, and for refactorings that preserve behavior.

## Build & Development Commands

Use `devenv shell` to get a shell with Rust and all dependencies installed.
Prefix commands with `devenv shell --` to run them directly.

- **Build**: `cargo build`
- **Run CLI**: `cargo run -- [args]`
- **Build with Nix**: `nix build`
- **Format**: `cargo fmt`
- **Lint**: `cargo clippy`
- **Run all tests**: `devenv-run-tests run tests`
- **Run single test**: `devenv-run-tests run tests --only <test_name>`
- **Run unit tests**: `cargo nextest run`
- **Run unit tests (single crate)**: `cargo nextest run -p <crate_name>`
- **Run all unit tests (including feature-gated)**: `cargo nextest run --features devenv/test-all`

## Maintainer workflows

Run `devenv update nix` and `nix flake update nix` to update the Nix input in
`devenv.lock` and `flake.lock`. Commit both lockfile changes together.

Follow the [release guide](RELEASE.md) when preparing a release.

## Architecture Overview

devenv is a Rust CLI tool that creates fast, declarative, reproducible developer environments using Nix. The codebase is organized as a Cargo workspace.

### Core Crates

- **devenv/** - Main CLI binary. Entry point is `main.rs` which handles three runtime modes (TUI, legacy CLI, tracing). Command dispatch happens in `devenv.rs`. CLI definitions use clap in `cli.rs`.

- **devenv-core/** - Shared types and abstractions:
  - `config.rs` - Configuration parsing (`devenv.yaml`, `devenv.local.yaml`)
  - `evaluator.rs` - The `Evaluator` trait that abstracts Nix evaluation
  - `store.rs` - The `Store` trait for talking to a Nix store
  - `backend.rs` - `Backend<E>`, devenv-shaped facade over an `Evaluator`
  - `paths.rs` - `DevenvPaths` on-disk layout

- **devenv-nix-backend/** - C FFI-based Nix backend using `nix-bindings-*` crates. Provides direct API access to Nix without subprocess spawning. This is the default backend.

- **devenv-tasks/** - DAG-based task execution system with caching, parallel execution, and privilege escalation support.

- **devenv-activity/** - Tracing-based activity system that powers the TUI progress display. Use `#[instrument_activity("description")]` macro for TUI-visible operations.

- **devenv-tui/** - Terminal UI for displaying build progress and activities.

- **devenv-eval-cache/** - SQLite-based caching for Nix evaluation results. Tracks file and env dependencies to invalidate cache.

- **devenv-cache-core/** - Shared utilities for file hashing and SQLite operations used by both eval and task caches.

- **devenv-run-tests/** - Test harness for integration tests. Runs tests in isolated temp directories with fresh environments.

- **tokio-shutdown/** - Graceful shutdown manager handling SIGINT/SIGTERM with cleanup coordination.

- **nix-conf-parser/** - Parser for `nix.conf` format (output of `nix config show`).

- **xtask/** - Build automation (manpage and shell completion generation).

### Configuration Flow

1. User creates `devenv.yaml` (inputs) and `devenv.nix` (configuration)
2. `Config::load()` in devenv-core parses YAML and resolves inputs
3. `Devenv::assemble()` generates a temporary flake structure in `.devenv/`
4. `NixBackend` evaluates the flake to produce shell environment or build outputs

### Key Patterns

- **Backend Architecture**: The `NixBackend` trait keeps Nix evaluation behind a stable interface.
- **Activity Tracing**: Use `#[instrument_activity("description")]` macro or `activity!(INFO, operation, "...")` for TUI-visible operations.
- **Error Handling**: Use `miette` for errors with `bail!()` and `?`. Custom error types use `thiserror`.
- **SQLite Migrations**: Both `devenv-eval-cache` and `devenv-tasks` use sqlx with migrations in `migrations/` directories.

## Testing

Integration tests live in `tests/` and `examples/` directories. Each test is a directory containing:

- `devenv.nix` - The configuration to test
- `.test.sh` - Test script (runs inside devenv shell by default)
- `.test-config.yml` (optional) - Test configuration:
  - `use_shell: false` - Run `.test.sh` directly, not in devenv shell
  - `git_init: false` - Don't initialize git repo in temp dir
  - `supported_systems` / `broken_systems` - Platform filtering
  - `max_closure_size: 1 GB` - Fail the test if its shell closure is larger than this

### Cargo Feature Flags

- **`devenv/test-all`** enables all feature-gated unit tests across the workspace.
- **`devenv/test-mcp`** enables MCP-related tests.
- **`devenv-shell/test-pty`** enables PTY-based session tests (requires a real terminal).
- **`deterministic-tui`** is available in both `devenv-shell` and `devenv-tui`.
  Replaces spinner animation and elapsed time formatting with static placeholders (`[TIME]`, fixed spinner frame) so that TUI snapshot tests produce deterministic output.
  Enabled automatically by `test-all` on both crates.

## Tracing / Debugging

Tracing is disabled by default.
Enable it with `--trace-to` using the syntax `[format:]destination`.
Multiple outputs can be active simultaneously by repeating the flag.

- **Trace to stderr**: `cargo run -- --trace-to stderr shell`
- **Trace to file**: `cargo run -- --trace-to file:/tmp/devenv.log shell`
- **Pretty format**: `cargo run -- --trace-to pretty:stderr shell`
- **JSON format** (default): `cargo run -- --trace-to json:stderr shell`
- **Full format**: `cargo run -- --trace-to full:stderr shell`
- **Multiple outputs**: `cargo run -- --trace-to pretty:stderr --trace-to json:file:/tmp/trace.json shell`

When format is omitted, defaults to json.
When any output targets stdout or stderr, the TUI is automatically disabled.

Environment variable `DEVENV_TRACE_TO` accepts comma-separated specs (e.g. `DEVENV_TRACE_TO=pretty:stderr,json:file:/tmp/t.json`).

### Authoring trace events

Use `tracing` (`trace!`, `debug!`, `info!`, `warn!`, `error!`) for developer diagnostics via `--trace-to` or `RUST_LOG`.
Use `activity!(...)`, `instrument_activity`, or `message(level, "...")` for user-facing output in the TUI or console.

Level choice:

- Use `error!` when an operation failed and the user needs to know.
- Use `warn!` when an operation succeeded through a fallback or retry.
- Use `info!` for major lifecycle events worth noting in a normal run.
- Use `debug!` for inexpensive diagnostics such as cache hits and misses, decision points, and request boundaries.
  Enable it with `--verbose`.
- Use `trace!` for detailed diagnostics such as loop iterations, individual bytes, and state transitions.
  These events can be frequent. Enable them explicitly with `RUST_LOG=trace`.

Rule of thumb: if an operator debugging a production issue would want it → `debug!`. If only the library author tracing internal flow would want it → `trace!`.

Message style: lowercase, no leading capital, no trailing period. Structured fields carry the data. Examples:

```rust
debug!(key_hash = %key, "cache hit");
trace!(error = %e, "task join error");
warn!(path = %p.display(), "failed to read file, falling back to default");
```

## Code Style

- **Error Handling**: Use `bail!()` not `panic!()`, propagate with `?`
- **No unsafe**: Don't use `unsafe` code

## Docs

When adding documentation in `docs/`, make sure to note the version the change was added in by checking `Cargo.toml`.

Use MDX and the shared site-kit component for version notices:

```mdx
import VersionCompatibility from '@cachix/site-kit/ui/VersionCompatibility.astro';

<VersionCompatibility version="X.Y.Z" />
```

New-feature notices are self-closing; put explanatory text after the component.
For changes to existing behavior, use `kind="changed"` with explanatory body content.

## Changelog

`CHANGELOG.md` follows this structure:

```
## <version> (unreleased)

### Bug Fixes

- Fixed <description> ([#<issue>](https://github.com/cachix/devenv/issues/<issue>)).

### Improvements

- <Description of improvement>.

### Breaking Changes

- **<Name>**: <Description>.
```

When updating the changelog:

1. Use `git log <last-release-commit>..HEAD` to find commits since the last release.
2. Skip automated commits (e.g. `Auto generate ...`) and test-only commits.
3. Group entries under **Bug Fixes**, **Improvements**, or **Breaking Changes**.
4. Link GitHub issues when referenced in commit messages (search for `Fixes`/`Closes`/`#` in commit bodies).
5. The unreleased section sits above the last release entry.
6. Write for users, not maintainers: describe the symptom and user-visible outcome. Omit implementation details (internal variable names, struct names, code paths). One or two sentences max.

## Files That Should Not Be Edited

- `docs/src/data/options.json` - Auto-generated from Nix module options
