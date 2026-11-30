{ pkgs
, config
, lib
, ...
}:
let
  cfg = config.languages.vhdl;
in
{
  options.languages.vhdl = {
    enable = lib.mkEnableOption "tools for VHDL Development.";
    package = lib.mkPackageOption pkgs "nvc" { };

    lsp = {
      enable = lib.mkEnableOption "VHDL Language Server." // {
        default = cfg.enable;
      };
      package = lib.mkPackageOption pkgs "vhdl-ls" {
        extraDescription = ''
          The VHDL language server package to use.

          You can see this example of [vhdl-ls configuration](https://github.com/VHDL-LS/rust_hdl#example-vhdl_lstoml--quickstart) to start.
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable {
    packages = [ cfg.package ] ++ lib.optional cfg.lsp.enable cfg.lsp.package;
  };
}
