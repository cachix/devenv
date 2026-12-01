---
title: "d"
---

<!-- Do not edit this generated file. Edit docs/src/individual-docs instead. -->


[comment]: # (Please add your documentation above this line)

## Options

### languages.d.enable

Whether to enable tools for D language development…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/d.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/d.nix)



### languages.d.package



The D compiler package to use (LDC by default).



*Type:*
package



*Default:*

```nix
pkgs.ldc
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/d.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/d.nix)



### languages.d.lsp.enable



Whether to enable D language server…



*Type:*
boolean



*Default:*

```nix
true
```



*Example:*

```nix
true
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/d.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/d.nix)



### languages.d.lsp.package



The serve-d package to use. The D language server package to use.



*Type:*
package



*Default:*

```nix
pkgs.serve-d
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/d.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/d.nix)
