---
title: "Basics"
---

Given a hello world example, click on the end of each line to get an explanation:

```nix title="devenv.nix"
{ pkgs, ... }: # ``devenv.nix`` is a function with inputs. `pkgs` is an [input](/inputs/) passed as a special argument to the function.

{ # Our function is returning an attribute set, similar to an object in JSON.
  env.GREET = "hello"; # Attributes can be nested and have similar values as in JSON.

  packages = [ pkgs.jq ];

  enterShell = ''
    echo $GREET
    jq --version
  ''; # Values can refer to the inputs. See [Inputs](/inputs/) for how to define inputs.
}
```

  We use a special input ``...`` at the end as a catch-all to avoid enumerating all of the inputs.
2. Our function is returning an attribute set, similar to an object in JSON.
3. Attributes can be nested and have similar values as in JSON.
4. Values can refer to the inputs. See [Inputs](/inputs/) for how to define inputs.


``enterShell`` allows you to execute bash code once the shell activates, while ``env`` allows you to set environment variables.

:::tip[Consider using tasks instead]
For more complex setup operations, consider using [tasks](/tasks/#entershell--entertest) instead of `enterShell`. Tasks provide better control over execution order, dependencies, and can run in parallel:
:::


```sh
$ devenv shell
Building shell ...
Entering shell ...

hello
jq-1.6

(devenv) $ echo $GREET
hello
```

See [Nix language tutorial](https://nix.dev/tutorials/first-steps/nix-language) for a 1-2 hour deep dive
that will allow you to read any Nix file.

## Running commands

Pass a command to `devenv shell` to run it inside the environment and exit:

```sh
$ devenv shell -- git log --oneline
```

For multiple commands, pipes, or `&&`, use `bash -c`:

```sh
$ devenv shell -- bash -c 'cd src && make'
```

## Shell prompt

To hide the `(devenv)` prefix, add this to your project's `devenv.yaml` or `devenv.local.yaml`:

```yaml
prompt_prefix: false
```

To disable it globally, set `shell.prompt_prefix: false` in your [user configuration](/tui-customization/)
at `~/.config/devenv/config.yaml` (or `$XDG_CONFIG_HOME/devenv/config.yaml`):

```yaml
version: 1
shell:
  prompt_prefix: false
```

The project setting takes precedence over the global setting. Set `prompt_prefix: true` in a project
to re-enable the prefix. The default is `true`.
This setting is useful when managing your prompt with tools such as Starship and takes effect
when you start a new shell.

## Shell history

By default, commands typed in `devenv shell` go to your global shell history.
To keep a separate history for a project, add this to its `devenv.yaml` or `devenv.local.yaml`:

```yaml
project_history: true
```

To enable it for every project, set `shell.project_history: true` in your [user configuration](/tui-customization/):

```yaml
version: 1
shell:
  project_history: true
```

The project setting takes precedence over the global setting. The default is `false`.
Bash, Zsh and Nushell store the history in the project's `.devenv` directory
(`bash_history`, `zsh_history`, or the `nu_history` directory), so it is not committed when
`.devenv*` is in your `.gitignore`, as `devenv init` sets up. Nushell needs version 0.112 or later.
Fish can only name a history session, so it keeps a per-project session named `devenv_<hash>`
in its own data directory. Your shell's other history settings, such as the history size, still apply.
The setting takes effect when you start a new shell.

## Environment Summary

If you'd like to print the summary of the current environment:

```sh
$ devenv info
...

# env
- DEVENV_DOTFILE: .../myproject/.devenv
- DEVENV_ROOT: .../myproject
- DEVENV_STATE: .../myproject/.devenv/state
- GREET: hello

# packages
- jq-1.6

# scripts

# processes

```
