{ pkgs
, config
, lib
, ...
}:

let
  toml = pkgs.formats.toml { };
  cfg = config.starship.config;
  starship = lib.getExe' config.starship.package "starship";
in
{
  options.starship = {
    enable = lib.mkEnableOption "the Starship.rs command prompt";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.starship;
      defaultText = lib.literalExpression "pkgs.starship";
      description = "The Starship package to use.";
    };

    config.enable = lib.mkEnableOption "Starship config override";

    config.path = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = lib.literalExpression "\${config.env.DEVENV_ROOT}/starship.toml";
      description = "The Starship configuration file to use.";
    };

    config.settings = lib.mkOption {
      type = toml.type;
      default = { };
      defaultText = lib.literalExpression "{}";
      description = "Starship configuration to use";
    };
  };

  config = lib.mkIf config.starship.enable {

    assertions = [
      {
        assertion = cfg.enable -> (lib.xor (cfg.path == null) (cfg.settings == { }));
        message = ''
          starship.config: one and only one of `path` or `settings` must be set if starship.config.enable == true
          Remove one of the two options.
        '';
      }
    ];

    packages = [
      config.starship.package
    ];

    enterShell = lib.optionalString cfg.enable "export STARSHIP_CONFIG=${
      if cfg.path != null then cfg.path else toml.generate "starship.toml" cfg.settings
    }";

    interactiveShell = {
      bash = ''eval "$(${starship} init bash)"'';
      zsh = ''eval "$(${starship} init zsh)"'';
      fish = "${starship} init fish | source";
      # Nushell can only source files that exist when it starts.
      nu = "source ${pkgs.runCommand "starship.nu" { } "HOME=$TMPDIR ${starship} init nu > $out"}";
    };
  };
}
