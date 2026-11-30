{ pkgs
, config
, lib
, ...
}:
let
  cfg = config.languages.asm;

  x86_64Assemblers = [
    "nasm"
    "fasm"
    "yasm"
  ];

  crossPlatforms = {
    arm = {
      prefixes = [
        "aarch64"
        "arm"
      ];
      default = "aarch64-multiplatform";
    };
    riscv = {
      prefixes = [ "riscv" ];
      default = "riscv64";
    };
  };

  compilersFor =
    prefixes:
    lib.filter (name: lib.any (prefix: lib.hasPrefix prefix name) prefixes) (
      lib.attrNames pkgs.pkgsCross
    );

  mkAssemblerOptions = name: {
    enable = lib.mkEnableOption "Enable ${name} Assembly.";
    package = lib.mkPackageOption pkgs name { };
  };

  mkCrossOptions =
    platform:
    { prefixes, default, ... }:
    let
      compilers = compilersFor prefixes;
    in
    {
      enable = lib.mkEnableOption "Cross Compilation for ${platform}";

      compiler = lib.mkOption {
        type = lib.types.enum compilers;
        inherit default;
        defaultText = lib.literalExpression "${default}";
        description = "`pkgs.pkgsCross` entry used as toolchain for ${platform}.";
      };

      package = lib.mkOption {
        type = lib.types.package;
        default = pkgs.pkgsCross.${cfg.${platform}.compiler}.stdenv.cc;
        defaultText = lib.literalExpression "pkgs.pkgsCross.\${config.languages.asm.\${platform}.compiler}.stdenv.cc";
        description = "Toolchain package (`stdenv.cc` of the selected compiler).";
      };
    };

  enabledPackages = lib.concatLists [
    (lib.concatMap
      (
        name: lib.optional cfg.x86_64.${name}.enable cfg.x86_64.${name}.package
      )
      x86_64Assemblers)

    (lib.concatMap (platform: lib.optional cfg.${platform}.enable cfg.${platform}.package) (
      lib.attrNames crossPlatforms
    ))
  ];
in
{
  options.languages.asm = {
    enable = lib.mkEnableOption "Tools for Assembly Development.";
    x86_64 = lib.genAttrs x86_64Assemblers mkAssemblerOptions;
  }
  // lib.mapAttrs mkCrossOptions crossPlatforms
  // {
    lsp = {
      enable = lib.mkEnableOption "Assembly Language Server." // {
        default = true;
      };
      package = lib.mkPackageOption pkgs "asm-lsp" {
        extraDescription = "The Assembly Language Server package to use.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    packages = enabledPackages ++ lib.optional cfg.lsp.enable cfg.lsp.package;
  };
}
