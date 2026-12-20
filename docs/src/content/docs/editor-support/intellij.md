---
title: "Intellij"
---

## Python Environment Configuration

For Python projects, most IDEs require direct access to the virtual environment to provide features like intelligent code completion, debugging, and package management. Since devenv stores the Python virtual environment in `.devenv/state/venv/`, you can improve IDE compatibility by creating a symbolic link in your project root.

Add this configuration to your `devenv.nix` file:

```nix
{ config, ... }:

{
  # Create a symlink to the Python virtual environment for IDE compatibility
  files."venv".source = "${config.devenv.state}/venv";
}
```

A `venv` symlink will be created in your project directory when you enter the devenv shell. The symlink points to the actual virtual environment location, allowing your IDE to automatically detect and configure the Python interpreter, installed packages, and development tools.
