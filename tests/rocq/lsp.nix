{
  lib,
  pkgs,
  module ? ../../src/modules/languages/rocq.nix,
}:
let
  # Cover both package sets regardless of which Rocq version CI pins.
  evaluate =
    rocqPackages: lsp:
    (lib.evalModules {
      specialArgs.pkgs = {
        inherit (pkgs) rocq-core;
        inherit rocqPackages;
      };
      modules = [
        module
        {
          options.packages = lib.mkOption { type = lib.types.listOf lib.types.package; };
          options.assertions = lib.mkOption {
            type = lib.types.listOf lib.types.attrs;
            default = [ ];
          };
          config.languages.rocq = {
            enable = true;
            inherit lsp;
          };
        }
      ];
    }).config;
  server = pkgs.hello;
  available = {
    coq-lsp = server;
  };
  withServer = [
    pkgs.rocq-core
    server
  ];
  compilerOnly = [ pkgs.rocq-core ];
  missing = evaluate { } { };
  forced = evaluate { } { enable = true; };
in
assert (evaluate available { }).packages == withServer;
assert (evaluate available { enable = false; }).packages == compilerOnly;
assert missing.packages == compilerOnly;
assert !missing.languages.rocq.lsp.enable;
assert lib.all (check: check.assertion) missing.assertions;
assert (evaluate { } { package = server; }).packages == withServer;
assert lib.any (check: !check.assertion) forced.assertions;
true
