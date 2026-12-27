---
title: "rocq"
---

<!-- Do not edit this generated file. Edit docs/src/individual-docs instead. -->


[comment]: # (Please add your documentation above this line)

## Options

### languages.rocq.enable

Whether to enable tools for Rocq Prover…



*Type:*
boolean



*Default:*

```nix
false
```



*Example:*

```nix
true
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix)



### languages.rocq.package



The rocq-core package to use. Rocq Prover package to use.



*Type:*
package



*Default:*

```nix
pkgs.rocq-core
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix)



### languages.rocq.lsp.enable



Whether to enable Rocq Prover Language Server…



*Type:*
boolean



*Default:*

```nix
config.languages.rocq.enable && config.languages.rocq.lsp.package != null
```



*Example:*

```nix
true
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix)



### languages.rocq.lsp.package



The Rocq language server package. VsRocq provides ` vsrocqtop ` for the
VsRocq editor extension. If VsRocq is unavailable, devenv uses
` coq-lsp ` when available or leaves the server disabled.



*Type:*
null or package



*Default:*

```nix
pkgs.rocqPackages.vsrocq-language-server or (pkgs.rocqPackages.coq-lsp or null)
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix)
