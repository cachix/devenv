{
  lib,
  pkgs,
  options,
  ...
}:
{
  languages.rocq.enable = true;

  assertions = [
    {
      assertion = import ./lsp.nix {
        inherit lib pkgs;
        module = builtins.head options.languages.rocq.enable.declarations;
      };
      message = "Rocq language server selection failed";
    }
  ];

  enterTest = ''
    if ! command -v rocq >/dev/null; then
      echo "ERROR: rocq not found"
      exit 1
    fi

    rocq compile hello.v
  '';
}
