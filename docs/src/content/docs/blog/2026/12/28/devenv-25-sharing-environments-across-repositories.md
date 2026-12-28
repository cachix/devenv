---
title: "devenv 2.5: Sharing environments across repositories"
date: 2026-12-28
draft: false
authors:
  - name: "Domen Kožar"
    picture: "https://github.com/domenkozar.png"
    url: "https://github.com/domenkozar"
---

Suppose you maintain a dozen services that use PostgreSQL. You can already put
the database setup in a shared `devenv.nix` and import it from each service.
But what happens when the shared environment needs another input, or imports
another directory through `devenv.yaml`?

In devenv 2.5, importing a directory from another repository also loads its
`devenv.yaml`. The project that imports it pins the shared configuration and
its dependencies in one `devenv.lock`.

## Share a backend environment

In a repository called `team`, put the PostgreSQL configuration in
`backend/devenv.nix`.

```nix title="backend/devenv.nix"
{ ... }: {
  services.postgres.enable = true;
}
```

Say you also want everyone to use the same Git diff algorithm. Keep that
setting in a separate module so other environments can use it too.

```nix title="backend/git/devenv.nix"
{ ... }: {
  git.config.diff.algorithm = "histogram";
}
```

Import the Git module from the backend directory.

```yaml title="backend/devenv.yaml"
imports:
  - ./git
```

Now add the shared repository to the service's `devenv.yaml`. Replace
`my-org/team` with your repository, or use `url: path:../team` to try this
with two local checkouts side by side.

```yaml title="devenv.yaml"
inputs:
  nixpkgs:
    url: github:cachix/devenv-nixpkgs/rolling
  team:
    url: github:my-org/team
    flake: false
imports:
  - team/backend
```

From the service directory, run `devenv shell -- git config --get diff.algorithm`.
It prints `histogram`. Run `devenv up postgres` to start the database.
The service only imports `team/backend`. The nested `./git` path resolves
inside the shared repository.

## Roll out a change one service at a time

When the team changes the shared environment, each service keeps using the
revision in its own lock file. Try the change in one service first.

```sh
devenv update team
git diff -- devenv.lock
devenv test
```

If the new revision adds an input, the same update locks it. If both projects
declare `nixpkgs`, the service's declaration wins. You can upgrade the shared
configuration without adopting a second package set. See the
[guide to composing environments](/composing-using-imports/#sharing-configuration-from-another-repository)
for details.

## Git settings for the project

The [Git integration](/git/) applies settings inside the environment without
editing anyone's Git configuration files. You can also use `git.attributes`
to select a merge driver for specific files.

If two branches add entries at the top of `CHANGELOG.md`, enable
[changelog-merge](/integrations/changelog-merge/) to keep both entries when
you merge locally.

```nix title="devenv.nix"
{ ... }: {
  changelog-merge.enable = true;
}
```

## Bring an existing machine configuration

[Machines](/machines/#use-an-existing-configuration) now accepts configurations
you already expose from a flake. For example, if an input named
`infrastructure` exports a NixOS configuration called `server`, you can use
it directly.

```nix title="devenv.nix"
{ inputs, ... }: {
  machines.server = {
    target.host = "root@server.example.com";
    nixos = inputs.infrastructure.nixosConfigurations.server;
  };
}
```

Run `devenv machines info` to inspect it without contacting the server.
You can also use existing nix-darwin and Home Manager configurations.

## Upgrading from 2.4

devenv once again evaluates projects in pure mode by default. If your
`devenv.nix` uses `builtins.currentSystem`, switch to
`pkgs.stdenv.hostPlatform.system`. If it reads an environment variable with
`builtins.getEnv`, consider reading it in a shell script instead. For projects
that need [impure evaluation](/files-and-variables/), set `impure: true` in
`devenv.yaml` or pass `--impure` for one command.

There are also fixes for everyday shell and process use. Repeated
`devenv shell -- <command>` calls reuse the same script when the environment
is unchanged. If PostgreSQL is already running under the native manager,
`devenv tasks run` can reuse it without starting a second database.

See the [2.5.0 changelog](https://github.com/cachix/devenv/blob/main/CHANGELOG.md#250-2026-12-28)
for the full list.
