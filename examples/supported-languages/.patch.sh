cat >devenv.local.nix <<'EOF'
{ pkgs, lib, inputs, ... }:
let
  compatiblePkl = inputs.pkl-nixpkgs.legacyPackages.${pkgs.stdenv.hostPlatform.system};
  needsOlderGradle = lib.versions.majorMinor pkgs.gradle_9.version == "9.9";
in
{
  # ARM is not supported.
  languages.unison.enable = lib.mkForce (!(pkgs.stdenv.hostPlatform.isLinux && pkgs.stdenv.hostPlatform.isAarch64));
  languages.standardml.enable = lib.mkForce (!pkgs.stdenv.hostPlatform.isAarch64);
  # https://github.com/NixOS/nixpkgs/issues/297019
  languages.purescript.enable = lib.mkForce (!pkgs.stdenv.hostPlatform.isAarch64);
  # Nixpkgs pairs this snapshot with ghc912. Selecting ghc9124 instead
  # builds ghcide with plain GHC 9.12.4, which panics in lookupIdSubst.
  languages.haskell.lsp.package = lib.mkIf (pkgs.ghc.version == "9.12.4.20261102") pkgs.haskell-language-server;
  android.enable = lib.mkForce (pkgs.stdenv.hostPlatform.isLinux && !pkgs.stdenv.hostPlatform.isAarch64);
  # Doesn't build on macOS or ARM.
  languages.odin.enable = lib.mkForce (!(pkgs.stdenv.hostPlatform.isDarwin || (pkgs.stdenv.hostPlatform.isLinux && pkgs.stdenv.hostPlatform.isAarch64)));
  # macOS is broken.
  languages.racket.enable = lib.mkForce (!pkgs.stdenv.hostPlatform.isDarwin);
  # Swift broken on Linux with GCC 14 - https://github.com/NixOS/nixpkgs/pull/468796
  languages.swift.enable = lib.mkForce pkgs.stdenv.hostPlatform.isDarwin;
  # lobster is marked broken on macOS
  languages.lobster.enable = lib.mkForce (!pkgs.stdenv.hostPlatform.isDarwin);
  # Verible's Bazel build fails in the nested Nix sandbox on macOS.
  # https://github.com/NixOS/nixpkgs/pull/599663
  languages.verilog.lsp.enable = lib.mkIf pkgs.stdenv.hostPlatform.isDarwin false;
  # These Pkl releases lock the Kotlin DSL plugin bundled with Gradle 9.8.
  languages.pkl.package = lib.mkIf (
    needsOlderGradle && pkgs.pkl.version == "0.32.1"
  ) compatiblePkl.pkl;
  languages.pkl.lsp.package = lib.mkIf (
    needsOlderGradle && pkgs.pkl-lsp.version == "0.8.0"
  ) compatiblePkl.pkl-lsp;
}
EOF
