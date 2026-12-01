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
false
```



*Example:*

```nix
true
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix)



### languages.rocq.lsp.package



The coq-lsp package to use. Rocq Prover LSP package to use.



*Type:*
package



*Default:*

```nix
pkgs.rocqPackages.coq-lsp
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/rocq.nix)
