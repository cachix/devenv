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
        default = pkgs.rocqPackages.coq-lsp or null;
        defaultText = lib.literalExpression "pkgs.rocqPackages.coq-lsp or null";
        description = "Rocq language server package, if available for this version of Rocq.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [{
      assertion = !cfg.lsp.enable || cfg.lsp.package != null;
      message = "Rocq's language server is unavailable. Set languages.rocq.lsp.package to a compatible package or disable languages.rocq.lsp.enable.";
    }];
    packages = [ cfg.package ]
      ++ lib.optional (cfg.lsp.enable && cfg.lsp.package != null) cfg.lsp.package;
  };
}
