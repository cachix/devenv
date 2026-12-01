---
title: "ada"
---

<!-- Do not edit this generated file. Edit docs/src/individual-docs instead. -->

## Options

### languages.ada.enable



Whether to enable Tools for Ada Development…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix)



### languages.ada.package



GNAT Compiler package used to build Ada projects.



*Type:*
package



*Default:*

```nix
"pkgs.gnatPackages.gnat"
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix)



### languages.ada.alire.enable

Whether to enable Alire Package Manager…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix)



### languages.ada.alire.package



Alire is a source-based package manager for the Ada and SPARK programming languages.



*Type:*
package



*Default:*

```nix
"pkgs.alire"
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix)



### languages.ada.gprbuild.enable



Whether to enable Ada Multi-language extensible build tool…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix)



### languages.ada.gprbuild.package



GPRbuild package used to build Ada and multi-language projects.



*Type:*
package



*Default:*

```nix
"pkgs.gnatPackages.gprbuild"
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/ada.nix)
