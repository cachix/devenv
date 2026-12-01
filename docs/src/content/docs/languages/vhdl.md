---
title: "vhdl"
---

<!-- Do not edit this generated file. Edit docs/src/individual-docs instead. -->


[comment]: # (Please add your documentation above this line)

## Options

### languages.vhdl.enable

Whether to enable tools for VHDL Development…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/vhdl.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/vhdl.nix)



### languages.vhdl.package



The nvc package to use.



*Type:*
package



*Default:*

```nix
pkgs.nvc
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/vhdl.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/vhdl.nix)



### languages.vhdl.lsp.enable



Whether to enable VHDL Language Server…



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
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/vhdl.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/vhdl.nix)



### languages.vhdl.lsp.package



The vhdl-ls package to use. The VHDL language server package to use.

You can see this example of [vhdl-ls configuration](https://github.com/VHDL-LS/rust_hdl#example-vhdl_lstoml--quickstart) to start.



*Type:*
package



*Default:*

```nix
pkgs.vhdl-ls
```

*Declared by:*
 - [https://github.com/cachix/devenv/blob/main/src/modules/languages/vhdl.nix](https://github.com/cachix/devenv/blob/main/src/modules/languages/vhdl.nix)
