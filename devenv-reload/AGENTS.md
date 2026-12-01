# AGENTS.md

## Build and Test Commands

```bash
devenv shell --no-reload  # Enter development environment
cargo build               # Build the library
cargo nextest run         # Run unit tests
cargo nextest run --features test-all  # Run all tests (including PTY tests)
```

## Architecture

This crate coordinates shell startup and rebuilds the shell environment when
watched files change. The shell session applies the environment in the running shell.

### Module Overview

- `coordinator.rs` contains `ShellCoordinator::run()`, the main entry point. The
  coordinator sends `ShellCommand`s and receives `ShellEvent`s through the
  frontend mailbox. The shell session owns the PTY and terminal.

- `builder.rs` defines the `ShellBuilder` trait for building the initial shell
  command and preparing the environment on reload. `BuildContext` carries the
  working directory, environment, trigger, file watcher, and reload file path.

- `config.rs` defines `Config` with the watched files and reload file path.

### Key Flow

1. The caller implements `ShellBuilder`.
2. `ShellCoordinator::run(config, builder, command_tx, event_rx)` builds the
   initial shell command and enters the watcher event loop.
3. File changes trigger `ShellBuilder::build_reload_env()`. The coordinator
   reports when the new environment is ready for the running shell to apply.
