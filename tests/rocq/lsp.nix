{
  lib,
  pkgs,
  module ? ../../src/modules/languages/rocq.nix,
}:
let
  # Cover each server combination regardless of which Rocq version CI pins.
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
          options.changelogs = lib.mkOption { type = lib.types.listOf lib.types.attrs; };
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
  both = {
    vsrocq-language-server = pkgs.hello;
    coq-lsp = pkgs.coreutils;
  };
  withServer = server: [
    pkgs.rocq-core
    server
  ];
  compilerOnly = [ pkgs.rocq-core ];
  missing = evaluate { } { };
  forced = evaluate { } { enable = true; };
in
assert (evaluate both { }).packages == withServer both.vsrocq-language-server;
assert
  (evaluate { inherit (both) vsrocq-language-server; } { }).packages
  == withServer both.vsrocq-language-server;
assert (evaluate { inherit (both) coq-lsp; } { }).packages == withServer both.coq-lsp;
assert (evaluate both { package = both.coq-lsp; }).packages == withServer both.coq-lsp;
assert (evaluate both { enable = false; }).packages == compilerOnly;
assert missing.packages == compilerOnly;
assert !missing.languages.rocq.lsp.enable;
assert lib.all (check: check.assertion) missing.assertions;
assert (evaluate { } { package = pkgs.hello; }).packages == withServer pkgs.hello;
assert lib.any (check: !check.assertion) forced.assertions;
true
