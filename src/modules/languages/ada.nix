{ pkgs
, config
, lib
, ...
}:
let
  cfg = config.languages.ada;

  # alr finds its own files through argv[0], so argv[0] must be the real binary.
  alire = pkgs.symlinkJoin {
    name = "${cfg.alire.package.name}-wrapped";
    paths = [ cfg.alire.package ];
    nativeBuildInputs = [ pkgs.makeWrapper ];
    postBuild = ''
      wrapProgram $out/bin/alr \
        --argv0 ${lib.getExe cfg.alire.package} \
        --suffix PATH : ${
        lib.makeBinPath [
          pkgs.curl
          pkgs.git
          pkgs.gnutar
          pkgs.unzip
        ]
      }
    '';
  };
in
{
  options.languages.ada = {
    enable = lib.mkEnableOption "Tools for Ada Development.";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.gnatPackages.gnat;
      defaultText = "pkgs.gnatPackages.gnat";
      description = "GNAT Compiler package used to build Ada projects.";
    };

    gprbuild = {
      enable =
        lib.mkEnableOption "Ada Multi-language extensible build tool."
        // {
          default = cfg.enable;
        };
      package = lib.mkOption {
        type = lib.types.package;
        default = pkgs.gnatPackages.gprbuild;
        defaultText = "pkgs.gnatPackages.gprbuild";
        description = "GPRbuild package used to build Ada and multi-language projects.";
      };
    };

    alire = {
      enable = lib.mkEnableOption "Alire Package Manager.";
      package = lib.mkOption {
        type = lib.types.package;
        default = pkgs.alire;
        defaultText = "pkgs.alire";
        description = "Alire is a source-based package manager for the Ada and SPARK programming languages.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    packages =
      [ cfg.package ]
      ++ lib.optional cfg.gprbuild.enable cfg.gprbuild.package
      ++ lib.optional cfg.alire.enable alire;
  };
}
