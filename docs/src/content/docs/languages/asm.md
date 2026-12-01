---
title: "asm"
---

<!-- Do not edit this generated file. Edit docs/src/individual-docs instead. -->


[comment]: # (Please add your documentation above this line)

## Options

### languages.asm.enable



Whether to enable Tools for Assembly Development…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.arm.enable



Whether to enable Cross Compilation for arm.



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.arm.package



Toolchain package (` stdenv.cc ` of the selected compiler).



*Type:*
package



*Default:*

```nix
pkgs.pkgsCross.${config.languages.asm.${platform}.compiler}.stdenv.cc
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.arm.compiler

` pkgs.pkgsCross ` entry used as toolchain for arm.



*Type:*
one of “aarch64-android”, “aarch64-android-prebuilt”, “aarch64-darwin”, “aarch64-embedded”, “aarch64-freebsd”, “aarch64-multiplatform”, “aarch64-multiplatform-musl”, “aarch64-unknown-uefi”, “aarch64-windows”, “aarch64be-embedded”, “arm-embedded”, “arm-embedded-nano”, “armhf-embedded”, “armv5tel-multiplatform”, “armv7a-android-prebuilt”, “armv7l-hf-multiplatform”



*Default:*

```nix
aarch64-multiplatform
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.lsp.enable



Whether to enable Assembly Language Server…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.lsp.package



The asm-lsp package to use. The Assembly Language Server package to use.



*Type:*
package



*Default:*

```nix
pkgs.asm-lsp
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.riscv.enable



Whether to enable Cross Compilation for riscv.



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.riscv.package



Toolchain package (` stdenv.cc ` of the selected compiler).



*Type:*
package



*Default:*

```nix
pkgs.pkgsCross.${config.languages.asm.${platform}.compiler}.stdenv.cc
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.riscv.compiler



` pkgs.pkgsCross ` entry used as toolchain for riscv.



*Type:*
one of “riscv32”, “riscv32-embedded”, “riscv64”, “riscv64-embedded”, “riscv64-musl”



*Default:*

```nix
riscv64
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.x86_64.fasm.enable



Whether to enable Enable fasm Assembly…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.x86_64.fasm.package



The fasm package to use.



*Type:*
package



*Default:*

```nix
pkgs.fasm
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.x86_64.nasm.enable



Whether to enable Enable nasm Assembly…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.x86_64.nasm.package



The nasm package to use.



*Type:*
package



*Default:*

```nix
pkgs.nasm
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.x86_64.yasm.enable



Whether to enable Enable yasm Assembly…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)



### languages.asm.x86_64.yasm.package



The yasm package to use.



*Type:*
package



*Default:*

```nix
pkgs.yasm
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/asm.nix)
