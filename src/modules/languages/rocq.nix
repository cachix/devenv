{ pkgs
, config
, lib
, ...
}:
let
  cfg = config.languages.rocq;
in
{
  options.languages.rocq = {
    enable = lib.mkEnableOption "tools for Rocq Prover.";
    package = lib.mkPackageOption pkgs "rocq-core" {
      extraDescription = "Rocq Prover package to use.";
    };
    lsp = {
      enable = lib.mkEnableOption "Rocq Prover Language Server." // {
        default = cfg.enable && cfg.lsp.package != null;
        defaultText = lib.literalExpression "config.languages.rocq.enable && config.languages.rocq.lsp.package != null";
      };
      package = lib.mkOption {
        type = lib.types.nullOr lib.types.package;
        default = pkgs.rocqPackages.vsrocq-language-server or (pkgs.rocqPackages.coq-lsp or null);
        defaultText = lib.literalExpression "pkgs.rocqPackages.vsrocq-language-server or (pkgs.rocqPackages.coq-lsp or null)";
        description = ''
          The Rocq language server package. VsRocq provides `vsrocqtop` for the
          VsRocq editor extension. If VsRocq is unavailable, devenv uses
          `coq-lsp` when available or leaves the server disabled.
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable {
    changelogs = [
      {
        date = "2026-12-20";
        title = "Rocq now uses VsRocq by default";
        when = cfg.lsp.enable && cfg.lsp.package != null && cfg.lsp.package == (pkgs.rocqPackages.vsrocq-language-server or null);
        description = ''
          Use the [VsRocq extension](https://github.com/rocq-prover/vsrocq) with
          `vsrocqtop` from your devenv shell. If your editor expects `coq-lsp`
          and your Rocq version provides it, set
          `languages.rocq.lsp.package = pkgs.rocqPackages.coq-lsp;`.
        '';
      }
    ];

    assertions = [{
      assertion = !cfg.lsp.enable || cfg.lsp.package != null;
      message = "Rocq's language server is unavailable. Set languages.rocq.lsp.package to a compatible package or disable languages.rocq.lsp.enable.";
    }];
    packages = [ cfg.package ]
      ++ lib.optional (cfg.lsp.enable && cfg.lsp.package != null) cfg.lsp.package;
  };
}
