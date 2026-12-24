{
  inputs,
  pkgs,
  lib,
  config,
  ...
}:
let
  components = import ../nix/nix-components.nix {
    inherit (inputs) nix;
    pkgs = inputs.nix.inputs.nixpkgs.legacyPackages.${pkgs.stdenv.system};
  };
in
{
  packages = [
    components.nix-everything.dev # Required for integration tests
    components.nix-expr-c
    components.nix-store-c
    components.nix-util-c
    components.nix-flake-c
    components.nix-cmd-c
    components.nix-fetchers-c
    components.nix-main-c
    pkgs.boehmgc
    pkgs.rustPlatform.bindgenHook
  ];

  languages.rust.enable = true;
}
