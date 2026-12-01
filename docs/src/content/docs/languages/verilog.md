---
title: "verilog"
---

<!-- Do not edit this generated file. Edit docs/src/individual-docs instead. -->


[comment]: # (Please add your documentation above this line)

## Options

### languages.verilog.enable

Whether to enable tools for Verilog/SystemVerilog Development…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/verilog.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/verilog.nix)



### languages.verilog.package



The verilator package to use. Verilog/SystemVerilog package to use.

By default, ` pkgs.verilator ` supports both Verilog and SystemVerilog.
You can use ` pkgs.sv-lang ` instead if you only need SystemVerilog support.



*Type:*
package



*Default:*

```nix
pkgs.verilator
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/verilog.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/verilog.nix)



### languages.verilog.lsp.enable



Whether to enable Verilog/SystemVerilog Language Server…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/verilog.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/verilog.nix)



### languages.verilog.lsp.package



The verible package to use. Verilog/SystemVerilog Language Server to use.

You can use ` pkgs.svls ` instead if you only need SystemVerilog LSP support.
See the [svls project](https://github.com/dalance/svls) for more details.



*Type:*
package



*Default:*

```nix
pkgs.verible
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/verilog.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/verilog.nix)
