{ pkgs, config, lib, self ? null, inputs ? { }, ... }:

let
  outerConfig = config;
  outputType = outerConfig.lib.types.output;

  # Input metadata used to build helpful errors when a machine references a
  # role or feature whose backing input is missing from devenv.yaml.
  diskoInputArgs = {
    name = "disko";
    url = "github:nix-community/disko";
    attribute = "machines.<name>.nixos";
    follows = [ "nixpkgs" ];
  };

  facterInputArgs = {
    name = "nixos-facter-modules";
    url = "github:nix-community/nixos-facter-modules";
    attribute = "machines.<name>.hardware.facter";
    follows = [ ];
  };

  nixDarwinInputArgs = {
    name = "nix-darwin";
    url = "github:LnL7/nix-darwin";
    attribute = "machines.<name>.nix-darwin";
    follows = [ "nixpkgs" ];
  };

  homeManagerInputArgs = {
    name = "home-manager";
    url = "github:nix-community/home-manager";
    attribute = "machines.<name>.home-manager";
    follows = [ "nixpkgs" ];
  };

  # Lazy input lookups. Each evaluates to `null` when the user has not added
  # the input, which we turn into a targeted error only when a machine
  # actually references the feature that needs it.
  disko = inputs.disko or null;
  facter = inputs.nixos-facter-modules or null;
  nixDarwin = inputs.nix-darwin or null;
  homeManager = inputs.home-manager or null;

  # Plain nixpkgs flakes expose lib.nixosSystem. devenv-nixpkgs intentionally
  # exposes a smaller library plus patched legacyPackages, so construct the
  # equivalent evaluator from its underlying nixpkgs source in that case.
  nixosSystemFor = system:
    if inputs.nixpkgs.lib ? nixosSystem then
      inputs.nixpkgs.lib.nixosSystem
    else if inputs.nixpkgs ? inputs
      && builtins.hasAttr "nixpkgs-src" inputs.nixpkgs.inputs
      && inputs.nixpkgs ? legacyPackages
      && builtins.hasAttr system inputs.nixpkgs.legacyPackages then
      args:
      import (inputs.nixpkgs.inputs."nixpkgs-src" + "/nixos/lib/eval-config.nix") (args // {
        # Avoid eval-config's impure builtins.currentSystem default and reuse
        # the patched package set exported by devenv-nixpkgs.
        system = null;
        pkgs = inputs.nixpkgs.legacyPackages.${system};
      })
    else
      throw "The nixpkgs input cannot construct a NixOS system for ${system}";

  # The CLI and SecretSpec are released together. Use the devenv package from
  # the same source as these modules so target-side resolution cannot silently
  # pick an unrelated (and potentially incompatible) nixpkgs SecretSpec.
  #
  # Flake consumers already provide the full devenv flake. The CLI deliberately
  # uses the lightweight `src/modules` flake, whose sourceInfo still points at
  # the repository root; in that case, load the root flake using its locked NAR
  # hash. This remains lazy unless a NixOS machine enables target resolution.
  devenvPackageFor = system:
    let
      devenvInput = inputs.devenv or (throw "The devenv input is required for target-side SecretSpec resolution");
      fullDevenvInput =
        if devenvInput ? packages then
          devenvInput
        else if devenvInput ? sourceInfo && devenvInput.sourceInfo ? outPath then
          let
            sourceInfo =
              if devenvInput.sourceInfo ? narHash then
                devenvInput.sourceInfo
              else
                builtins.fetchTree {
                  type = "path";
                  path = devenvInput.sourceInfo.outPath;
                };
          in
          builtins.getFlake (builtins.unsafeDiscardStringContext
            "path:${sourceInfo.outPath}?narHash=${sourceInfo.narHash}")
        else
          throw "The devenv input does not expose packages or locked source metadata";
    in
      fullDevenvInput.packages.${system}.devenv or
        (throw "The devenv input does not provide a devenv package for ${system}");

  # Resolve a user-provided `hardware.facter` value to a path. Users may pass
  # either a Nix path literal (preferred) or a string relative to the project
  # root, so the option accepts both.
  resolveFacterPath = value:
    if value == null then null
    else if builtins.isPath value then value
    else if lib.hasPrefix "/" value then /. + value
    else /. + (outerConfig.devenv.root + "/" + value);

  # Resolve a user-provided `install.{extraFiles.source,encryptionKeys}` path
  # string to an absolute filesystem path *without* coercing through a Nix
  # path literal. Using strings throughout is load-bearing: coercing the
  # value to a Nix path would `/nix/store`-import the secret, which is
  # exactly what callers need to avoid for LUKS keys and age identities.
  resolveInstallPath = value:
    if lib.hasPrefix "/" value then value
    else "${outerConfig.devenv.root}/${value}";

  isConfiguration = value: value._type or null == "configuration";

  configurationType = class: lib.mkOptionType {
    name = "${class}Configuration";
    description = "evaluated ${class} configuration";
    descriptionClass = "noun";
    check = isConfiguration;
    merge = loc: defs:
      let
        value = lib.options.mergeOneOption loc defs;
      in
      if value ? class && value.class != class then
        throw "The option `${lib.showOption loc}' expects a ${class} configuration, but it is a ${value.class} configuration."
      else
        value;
  };

  roleType = class: lib.types.nullOr (lib.types.either (configurationType class) lib.types.deferredModule);

  devenvNixosModules = machine: [
    ./machines/recovery.nix
    ./machines/facts.nix
    ({ pkgs, ... }:
      let
        targetDevenv = devenvPackageFor machine.system;
        # Copy only the bundled resolver out of the target-architecture
        # devenv package. The installed system therefore does not retain
        # devenv's larger runtime closure just to run SecretSpec once.
        targetSecretspec = pkgs.runCommand "devenv-bundled-secretspec" { } ''
          install -Dm755 ${targetDevenv}/bin/secretspec $out/bin/secretspec
        '';
        targetSecretspecPackages = machine.install.secretspec.extraPackages pkgs;
        targetSecretspecRuntime = pkgs.buildEnv {
          name = "devenv-machines-secretspec-runtime";
          paths = [ targetSecretspec ] ++ targetSecretspecPackages;
          pathsToLink = [ "/bin" ];
          ignoreCollisions = true;
        };
        targetSecretspecLauncher = pkgs.writeShellScriptBin "devenv-machines-secretspec" ''
          export PATH=${targetSecretspecRuntime}/bin:$PATH
          exec ${targetSecretspec}/bin/secretspec "$@"
        '';
      in
      lib.mkIf
        (machine.install.secrets != { } && machine.install.secretspec.execution == "target")
        {
          # Target-side bootstrap resolution runs after nixos-install but
          # before reboot. The private launcher calls devenv's bundled
          # resolver by exact store path and exposes helpers through its
          # own PATH. Only that launcher enters the system profile:
          # another package cannot replace the resolver, and helpers do
          # not pollute the installed machine's global command namespace.
          environment.systemPackages = [ targetSecretspecLauncher ];
        })
  ];

  nixosEval = machine:
    if isConfiguration machine.nixos then
      machine.nixos.extendModules { modules = devenvNixosModules machine; }
    else if disko == null && machine.images == { } then
      throw (outerConfig.lib._mkInputError diskoInputArgs)
    else
      let
        facterModules =
          if machine.hardware.facter != null then
            if facter == null then
              throw (outerConfig.lib._mkInputError facterInputArgs)
            else [
              facter.nixosModules.facter
              { facter.reportPath = resolveFacterPath machine.hardware.facter; }
            ]
          else [ ];
      in
      (nixosSystemFor machine.system) {
        specialArgs = { inherit inputs self; };
        modules = [
          { nixpkgs.hostPlatform = machine.system; }
          machine.nixos
        ] ++ lib.optional (disko != null) disko.nixosModules.disko ++ devenvNixosModules machine ++ facterModules;
      };

  # Build the nix-darwin toplevel closure for a machine's `nix-darwin` module.
  buildNixDarwinToplevel = machine:
    if isConfiguration machine.nix-darwin then
      machine.nix-darwin.config.system.build.toplevel
    else if nixDarwin == null then
      throw (outerConfig.lib._mkInputError nixDarwinInputArgs)
    else
      (nixDarwin.lib.darwinSystem {
        inherit (machine) system;
        specialArgs = { inherit inputs self; };
        modules = [ machine.nix-darwin ];
      }).config.system.build.toplevel;

  homeManagerEval = machine:
    if isConfiguration machine.home-manager then
      machine.home-manager
    else if homeManager == null then
      throw (outerConfig.lib._mkInputError homeManagerInputArgs)
    else
      homeManager.lib.homeManagerConfiguration {
        # devenv's default nixpkgs input is the devenv-nixpkgs flake, whose
        # root is not itself importable as a nixpkgs package set. Both it and
        # a regular nixpkgs flake expose the package set through
        # legacyPackages.
        pkgs = inputs.nixpkgs.legacyPackages.${machine.system};
        extraSpecialArgs = { inherit inputs self; };
        modules = [ machine.home-manager ];
      };

  # Build the home-manager activation package for a machine's `home-manager`
  # module. A machine has one shared SSH target, which is commonly root for a
  # combined NixOS + home-manager deployment. Wrap the upstream activation so
  # it always runs as the configured home-manager user with the matching HOME.
  buildHomeManagerToplevel = machine:
    let
      evaluated = homeManagerEval machine;
      machinePkgs = evaluated.pkgs;
      activationPackage = evaluated.activationPackage;
      homeUser = evaluated.config.home.username;
      homeDirectory = toString evaluated.config.home.homeDirectory;
      activationDriver = machinePkgs.writeShellScript "devenv-home-manager-activate" ''
        set -eu

        user=${lib.escapeShellArg homeUser}
        home=${lib.escapeShellArg homeDirectory}
        activate=${lib.escapeShellArg "${activationPackage}/activate"}

        if [ "$(id -un)" = "$user" ]; then
          exec env USER="$user" LOGNAME="$user" HOME="$home" "$activate" "$@"
        fi

        if [ "$(id -u)" -eq 0 ] && command -v runuser >/dev/null 2>&1; then
          exec runuser -u "$user" -- \
            env USER="$user" LOGNAME="$user" HOME="$home" "$activate" "$@"
        fi

        if command -v sudo >/dev/null 2>&1; then
          exec sudo -H -u "$user" -- \
            env USER="$user" LOGNAME="$user" HOME="$home" "$activate" "$@"
        fi

        echo "home-manager activation must run as $user, but the current user is $(id -un) and neither runuser nor sudo is available" >&2
        exit 1
      '';
    in
    machinePkgs.symlinkJoin {
      name = "devenv-home-manager-generation";
      paths = [ activationPackage ];
      postBuild = ''
        rm -f "$out/activate"
        ln -s ${activationDriver} "$out/activate"
        if [ -d "$out/bin" ]; then
          rm -f "$out/bin/home-manager-generation"
          ln -s ${activationDriver} "$out/bin/home-manager-generation"
        fi
      '';
    };

  targetOptions = lib.types.submodule {
    options = {
      system = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "System selected for deploying an image machine. May be omitted when systems has one entry.";
      };
      image = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Image format selected for deployment. May be omitted when images has one entry.";
      };
      host = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          SSH destination used by `devenv machines install` and `devenv machines deploy`.
          Accepts `user@host`, `user@host:port`, or a full `ssh://user@host:port` URI.
          Leave unset for image-only builds or to activate home-manager on the current host.
          Setting it to `"localhost"` is not the same as omitting it: `"localhost"` still routes through SSH.
        '';
        example = "root@laptop.local";
      };

      sshOpts = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = ''
          Extra `ssh -o` options applied before devenv's defaults
          (`StrictHostKeyChecking=accept-new` and a bounded `ConnectTimeout`).
          OpenSSH keeps the first value for most settings, so this list
          overrides the defaults. Installs that transmit SecretSpec bootstrap
          values, encryption keys, or extra files force stricter
          non-overridable SSH settings.
        '';
        example = lib.literalExpression ''[ "-o" "IdentitiesOnly=yes" "-o" "ConnectTimeout=10" ]'';
      };
    };
  };

  machineOptions = lib.types.submodule ({ name, config, ... }: {
    options = {
      system = lib.mkOption {
        type = lib.types.str;
        apply = system:
          assert lib.assertMsg
            (lib.all
              (role: !(isConfiguration role) || role.pkgs.stdenv.hostPlatform.system == system)
              [ config.nixos config.nix-darwin config.home-manager ])
            "machines.${name}.system must match every supplied configuration's architecture.";
          system;
        description = "System architecture for the machine.";
        default =
          let
            configuration = lib.findFirst
              isConfiguration
              null
              [ config.nixos config.nix-darwin config.home-manager ];
          in
          if configuration != null then configuration.pkgs.stdenv.hostPlatform.system else pkgs.stdenv.system;
        defaultText = lib.literalExpression "configuration.pkgs.stdenv.hostPlatform.system or pkgs.stdenv.system";
        example = "x86_64-linux";
      };

      systems = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ config.system ];
        defaultText = lib.literalExpression "[ config.system ]";
        apply = systems:
          if systems == [ ] || builtins.length systems != builtins.length (lib.unique systems) then
            throw "machines.${name}.systems must be a nonempty list of distinct systems"
          else if config.images != { } && lib.any (system: !(builtins.elem system [ "x86_64-linux" "aarch64-linux" ])) systems then
            throw "machines.${name}.systems only supports x86_64-linux and aarch64-linux for images"
          else if config.images != { } && isConfiguration config.nixos && systems != [ config.system ] then
            throw "machines.${name}.systems must match the supplied NixOS configuration's architecture (${config.system})"
          else systems;
        description = "Target systems for the image build matrix. Defaults to the existing machine system.";
      };

      images = lib.mkOption {
        type = lib.types.lazyAttrsOf (lib.types.nullOr lib.types.deferredModule);
        default = { };
        apply = definitions:
          let
            # A disabled mkIf entry in lazyAttrsOf falls back to null. Keep
            # failures deferred until their format is explicitly selected.
            images = lib.filterAttrs (_: module: !(builtins.tryEval (module == null)).value) definitions;
          in
          if images != { } && config.nixos == null then
            throw "machines.${name}.images requires a nixos module"
          else if images != { } && config.nix-darwin != null then
            throw "machines.${name}.images cannot be combined with nix-darwin"
          else if lib.any (format: !(builtins.elem format [ "amazon" "google-compute" ])) (builtins.attrNames images) then
            throw "machines.${name}.images supports amazon and google-compute"
          else images;
        description = "Image formats to build, with additional NixOS configuration for each format.";
      };

      build.images = lib.mkOption {
        # Keep the lazy merge local. config.lib's `anything` type wraps
        # functions and recursively merges their results, forcing siblings.
        type = (lib.types.lazyAttrsOf (lib.types.lazyAttrsOf lib.types.package)) // {
          name = "outputOf";
          description = "machine image outputs";
        };
        default = { };
        internal = true;
        description = "Image artifacts indexed by system and format.";
      };

      _imageEvals = lib.mkOption {
        type = lib.types.raw;
        internal = true;
        visible = false;
        description = "Lazy provider-specific configurations for each image system.";
      };

      target = lib.mkOption {
        type = targetOptions;
        default = { };
        description = "SSH destination for install and deploy. See the `target.host` and `target.sshOpts` suboptions.";
      };

      nixos = lib.mkOption {
        type = roleType "nixos";
        description = "NixOS configuration for the machine.";
        default = null;
        example = lib.literalExpression ''
          {
            fileSystems."/".device = "/dev/sda1";
            boot.loader.systemd-boot.enable = true;
            services.openssh.enable = true;
          }
        '';
      };

      hardware = lib.mkOption {
        type = lib.types.submodule {
          options = {
            facter = lib.mkOption {
              type = lib.types.nullOr (lib.types.either lib.types.path lib.types.str);
              default = if config.images != { } then null else ".machines/${name}/facter.json";
              defaultText = lib.literalExpression ''if config.images != { } then null else ".machines/''${name}/facter.json"'';
              description = ''
                Path to the [nixos-facter](https://github.com/nix-community/nixos-facter) hardware report for this machine.

                Accepts either a Nix path literal or a string path relative to the devenv project root.
                Defaults to `null` for image machines. Otherwise it defaults to
                `.machines/<name>/facter.json`, which `devenv machines install` generates
                on first run by probing the target over SSH. The report must be committed to git so that
                teammates and CI can build the machine closure without reaching the target.

                Set to `null` to opt this machine out of facter, for example when it carries a hand written
                `hardware-configuration.nix` instead. Only applies to machines with a `nixos` module set;
                `nix-darwin` and `home-manager` entries ignore this option.
              '';
              example = lib.literalExpression "./hardware/web1.json";
            };
          };
        };
        default = { };
        description = "Hardware detection settings for this machine.";
      };

      install = lib.mkOption {
        type = lib.types.submodule {
          options = {
            kexec = lib.mkOption {
              type = lib.types.submodule {
                options = {
                  image = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Override the default nixos-images kexec tarball URL. Set this for
                      custom installer images, non-standard architectures, or VPN-enabled
                      installers. Must be an HTTP(S) URL fetched on the remote target.
                    '';
                    example = "https://example.com/custom-kexec-aarch64.tar.gz";
                  };

                  postSshPort = lib.mkOption {
                    type = lib.types.nullOr lib.types.port;
                    default = null;
                    description = ''
                      SSH port to reconnect to after kexec lands in the installer. Set
                      this when the live sshd on the target listens on a non-22 port. All
                      subsequent install phases (facter, disko, nixos-install) use this
                      port.
                    '';
                    example = 2222;
                  };
                };
              };
              default = { };
              description = "Kexec override settings for `devenv machines install`.";
            };

            extraFiles = lib.mkOption {
              type = lib.types.attrsOf (lib.types.submodule {
                options = {
                  source = lib.mkOption {
                    type = lib.types.str;
                    description = ''
                      Local path to the file to copy onto the installed system.
                      Accepts an absolute path or a path relative to the devenv project root.
                      Must be a string (not a Nix path literal) so secrets stay on the host
                      running `devenv machines install` and never enter `/nix/store`.
                    '';
                  };
                  owner = lib.mkOption {
                    type = lib.types.str;
                    default = "0:0";
                    description = "Numeric owner in `uid:gid` format applied via chown on the target.";
                  };
                  mode = lib.mkOption {
                    type = lib.types.str;
                    default = "0644";
                    description = "File mode applied via chmod on the target.";
                  };
                };
              });
              default = { };
              description = ''
                Files to copy onto the installed system after `nixos-install` but
                before reboot. Attribute names are absolute target paths (e.g.
                `"/var/lib/secret-age-key"`). Use this for age/sops master keys,
                SSH host keys, or `/var/lib/*` seeds that need to exist on first boot.
                Matches nixos-anywhere's `--extra-files` and `--chown`.
              '';
              example = lib.literalExpression ''
                {
                  "/var/lib/secret-age-key" = {
                    source = "secrets/age.key";
                    owner = "0:0";
                    mode = "0600";
                  };
                }
              '';
            };

            secretspec = lib.mkOption {
              type = lib.types.submodule {
                options = {
                  execution = lib.mkOption {
                    type = lib.types.enum [ "local" "target" ];
                    default = "local";
                    description = ''
                      Where SecretSpec resolves bootstrap values. `local`
                      resolves on the workstation and streams values over SSH.
                      `target` sends only a self-contained SecretSpec manifest and
                      resolves through the provider on the installer machine.
                    '';
                  };
                  provider = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Explicit target-side provider override. When unset, devenv
                      does not pass `--provider`; SecretSpec selects providers
                      from the manifest, target environment, and target-global
                      configuration. The workstation provider is never inherited.
                      Provider credentials must be available independently on the
                      installer and are never forwarded by devenv. This option is
                      non-secret metadata and must not contain credentials; use a
                      provider alias or target-global configuration instead.
                    '';
                  };
                  profile = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    description = ''
                      Explicit target-side profile override. When unset, devenv
                      does not pass `--profile`; SecretSpec selects the profile
                      from the target environment or target-global configuration,
                      falling back to `default`. The workstation profile is never
                      inherited.
                    '';
                  };
                  extraPackages = lib.mkOption {
                    type = lib.types.functionTo (lib.types.listOf lib.types.package);
                    default = _targetPkgs: [ ];
                    defaultText = lib.literalExpression "_targetPkgs: [ ]";
                    example = lib.literalExpression "targetPkgs: [ targetPkgs.sops targetPkgs.pass ]";
                    description = ''
                      Function selecting additional target-architecture packages
                      required by the chosen SecretSpec providers, such as `sops`
                      or `pass`. These packages are included in a private resolver
                      runtime for target execution, not the system-wide command
                      namespace.
                    '';
                  };
                };
              };
              default = { };
              description = "How install-time SecretSpec bootstrap values are resolved.";
            };

            secrets = lib.mkOption {
              type = lib.types.attrsOf (lib.types.submodule {
                options = {
                  secret = lib.mkOption {
                    type = lib.types.str;
                    description = ''
                      Name of the secret in the active SecretSpec profile. The
                      value is resolved at install time according to
                      `install.secretspec.execution` and is never included in
                      machine metadata or a Nix store path.
                    '';
                    example = "WEB1_AGE_KEY";
                  };
                  owner = lib.mkOption {
                    type = lib.types.str;
                    default = "0:0";
                    description = "Numeric owner in `uid:gid` format applied via chown on the target.";
                  };
                  mode = lib.mkOption {
                    type = lib.types.str;
                    default = "0600";
                    description = ''
                      File mode applied via chmod on the target. Special and
                      execute bits, group write, and every permission for
                      other users are rejected. Modes such as 0400, 0600, and
                      0640 are accepted.
                    '';
                  };
                };
              });
              default = { };
              description = ''
                Bootstrap files populated from the active SecretSpec profile
                after `nixos-install` and before reboot. Attribute names are
                absolute paths in the installed system. Local execution streams
                values over strictly authenticated SSH; target execution sends
                only a self-contained declaration manifest and fetches values
                on the installer.
                Both modes atomically install files without placing values in
                `/nix/store`.

                Local execution requires SecretSpec to be enabled in
                `devenv.yaml`; use the global `--secretspec-provider` and
                `--secretspec-profile` flags to select its source. Target
                execution only requires `secretspec.toml` and leaves provider
                and profile selection to the target unless explicitly overridden
                by `install.secretspec`.
              '';
              example = lib.literalExpression ''
                {
                  "/var/lib/sops-nix/key.txt" = {
                    secret = "WEB1_AGE_KEY";
                    owner = "0:0";
                    mode = "0600";
                  };
                }
              '';
            };

            encryptionKeys = lib.mkOption {
              type = lib.types.attrsOf lib.types.str;
              default = { };
              description = ''
                Keyfiles dropped onto the installer **before disko runs**, so LUKS
                layouts with `passwordFile = "/tmp/luks.key"` can unlock. Attribute
                names are absolute target paths on the installer; values are local
                source paths (string, absolute or relative to the devenv project root)
                on the host running `devenv machines install`. Strings — not Nix path
                literals — so LUKS keys never enter `/nix/store`.
              '';
              example = lib.literalExpression ''
                {
                  "/tmp/luks.key" = "secrets/luks.key";
                }
              '';
            };

            copyHostKeys = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = ''
                Copy `/etc/ssh/ssh_host_*` from the live installer into the
                installed system before reboot. This keeps the SSH identity
                stable between the post-kexec installer and the first boot, so
                that identity's `known_hosts` entry keeps working.
              '';
            };
          };
        };
        default = { };
        description = "Install-time settings for `devenv machines install`.";
      };

      home-manager = lib.mkOption {
        type = roleType "homeManager";
        description = "Home Manager configuration for the machine.";
        default = null;
        example = lib.literalExpression ''
          {
            home.username = "jdoe";
            home.homeDirectory = "/home/jdoe";
            programs.git.enable = true;
          }
        '';
      };

      nix-darwin = lib.mkOption {
        type = roleType "darwin";
        description = "nix-darwin configuration for the machine.";
        default = null;
        example = lib.literalExpression ''
          { pkgs, ... }: {
            environment.systemPackages = [
              pkgs.vim
            ];
            services.nix-daemon.enable = true;
          }
        '';
      };

      # Computed build outputs. These are picked up by the `build` walker in
      # `devenv-nix-backend/bootstrap/bootstrapLib.nix` because the walker
      # recurses into `attrsOf submodule` options and collects output-typed
      # sub-options. The result is that
      #     devenv build machines.<name>
      # builds every defined role for that machine (flattening to paths like
      # `machines.<name>.build.nixos`), and
      #     devenv build machines.<name>.build.<role>
      # builds a single role.
      build.nixos = lib.mkOption {
        type = outputType;
        default = null;
        internal = true;
        description = "Built NixOS system toplevel for this machine, or null if no `nixos` module is set.";
      };

      build.deployer = lib.mkOption {
        type = outputType;
        default = null;
        internal = true;
        description = "Target-platform NixOS deployment executor.";
      };

      deploy.facts = lib.mkOption {
        type = lib.types.attrs;
        internal = true;
        readOnly = true;
        description = "Evaluated NixOS access facts; reading these does not build the system.";
      };

      deploy.healthCheck = lib.mkOption {
        type = lib.types.lines;
        default = "true";
        description = ''
          Root shell commands run on the target after transactional NixOS activation.
          A nonzero exit or failure to finish before `deploy.rollbackTimeout`
          prevents confirmation and triggers rollback at the deadline.
          Use absolute store paths for required tools.
        '';
      };

      deploy.rollbackTimeout = lib.mkOption {
        type = lib.types.ints.between 30 600;
        default = 300;
        description = ''
          Seconds allowed for transactional activation, health checks and SSH
          confirmation together. A target-side watchdog restores the previous
          system if this deadline expires without confirmation.
        '';
      };

      build.nix-darwin = lib.mkOption {
        type = outputType;
        default = null;
        internal = true;
        description = "Built nix-darwin system toplevel for this machine, or null if no `nix-darwin` module is set.";
      };

      build.home-manager = lib.mkOption {
        type = outputType;
        default = null;
        internal = true;
        description = "Built home-manager activation package for this machine, or null if no `home-manager` module is set.";
      };

      build.diskoScript = lib.mkOption {
        type = outputType;
        default = null;
        internal = true;
        description = "Disko partitioning script (destroy + create + mount) for this machine.";
      };

      build.diskoFormatScript = lib.mkOption {
        type = outputType;
        default = null;
        internal = true;
        description = "Disko format script (create without destroy) for this machine.";
      };

      build.diskoMountScript = lib.mkOption {
        type = outputType;
        default = null;
        internal = true;
        description = "Disko mount script (mount only, no partitioning) for this machine.";
      };

      # Share the selected NixOS evaluation between deployment and install checks.
      _nixosEval = lib.mkOption {
        type = lib.types.unspecified;
        internal = true;
        visible = false;
        default = null;
        description = "Shared internal NixOS evaluation result for this machine.";
      };

      installCheck = lib.mkOption {
        visible = false;
        type = lib.types.submodule {
          options = {
            hasRootAuth = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Whether the evaluated NixOS root account has a password or authorized SSH key.";
            };
            hasDisko = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Whether the evaluated NixOS configuration includes disko.";
            };
          };
        };
        internal = true;
        default = { };
      };
    };

    config =
      let
        imageNames = builtins.attrNames config.images;
        hasImages = imageNames != [ ];
        deployable = config.nixos != null && (!hasImages || config.target.host != null);
        installable = config.nixos != null && !hasImages;
        selectedSystem =
          if !hasImages then config.system
          else if config.target.system != null && builtins.elem config.target.system config.systems then config.target.system
          else if config.target.system == null && builtins.length config.systems == 1 then builtins.head config.systems
          else throw "machines.${name}.target.system must select one of machines.${name}.systems for deployment";
        selectedImage =
          if config.target.image != null && builtins.elem config.target.image imageNames then config.target.image
          else if config.target.image == null && builtins.length imageNames == 1 then builtins.head imageNames
          else throw "machines.${name}.target.image must select one of machines.${name}.images for deployment";
        homeMachine =
          if hasImages && deployable then
            assert lib.assertMsg
              (!isConfiguration config.home-manager || selectedSystem == config.system)
              "machines.${name}.target.system must match the supplied Home Manager configuration's architecture.";
            config // { system = selectedSystem; }
          else config;
      in
      {
        # Share each provider evaluation between the artifact and deployment.
        # Deployment reads config and pkgs without evaluating the disk builder.
        _imageEvals = lib.genAttrs (if hasImages then config.systems else [ ]) (system:
          let base = nixosEval (config // { inherit system; });
          in lib.mapAttrs
            (format: module:
              let
                provider = base.config.image.modules.${format} or
                  (throw "The nixpkgs input does not support the ${format} image variant");
                evaluated = base.extendModules {
                  modules = [ provider module ] ++ lib.optional (format == "google-compute" && system == "aarch64-linux") {
                    virtualisation.googleComputeImage.efi = lib.mkDefault true;
                  };
                };
              in
              {
                inherit (evaluated) config pkgs;
                image = evaluated.config.system.build.image;
              }
            )
            config.images);
        _nixosEval = lib.mkIf deployable (
          if hasImages then config._imageEvals.${selectedSystem}.${selectedImage}
          else nixosEval config
        );
        deploy.facts = if deployable then config._nixosEval.config.devenvMachineFacts else { };

        build =
          let
            diskoOutput = output:
              config._nixosEval.config.system.build.${output}
                or (throw "machines.${name}: `devenv machines install` needs disko in the NixOS configuration");
          in
          {
            images = lib.mapAttrs (_system: formats: lib.mapAttrs (_format: evaluated: evaluated.image) formats) config._imageEvals;
            deployer = lib.mkIf deployable (lib.mkDefault (import ./machines/deploy.nix {
              pkgs = config._nixosEval.pkgs;
              inherit (config.deploy) healthCheck rollbackTimeout;
            }));
            nixos = lib.mkIf deployable (lib.mkDefault config._nixosEval.config.system.build.toplevel);
            diskoScript = lib.mkIf installable (lib.mkDefault (diskoOutput "diskoScript"));
            diskoFormatScript = lib.mkIf installable (lib.mkDefault (diskoOutput "formatScript"));
            diskoMountScript = lib.mkIf installable (lib.mkDefault (diskoOutput "mountScript"));
            nix-darwin = lib.mkIf (config.nix-darwin != null) (lib.mkDefault (buildNixDarwinToplevel config));
            home-manager = lib.mkIf (config.home-manager != null) (lib.mkDefault (buildHomeManagerToplevel homeMachine));
          };

        # Lazy: only forced when the CLI reads `installCheck.hasRootAuth`
        # (i.e. during `devenv machines install`), never during `info`/`deploy`.
        # For home-manager-only machines the default `hasRootAuth = false` stays.
        installCheck = lib.mkIf installable {
          hasDisko = config._nixosEval.options ? disko;
          hasRootAuth =
            let
              root = config._nixosEval.config.users.users.root or { };
              keys = root.openssh.authorizedKeys.keys or [ ];
              keyFiles = root.openssh.authorizedKeys.keyFiles or [ ];
              hashAllowsLogin = hash:
                hash != null
                && !(lib.hasPrefix "!" hash)
                && !(lib.hasPrefix "*" hash);
              hasPassword =
                hashAllowsLogin (root.hashedPassword or null)
                || hashAllowsLogin (root.initialHashedPassword or null)
                || (root.hashedPasswordFile or null) != null
                || (root.password or null) != null
                || (root.initialPassword or null) != null;
            in
            keys != [ ] || keyFiles != [ ] || hasPassword;
        };
      };
  });
in
{
  imports = [
    (lib.mkRenamedOptionModule [ "configurations" ] [ "machines" ])
  ];

  options = {
    machines = lib.mkOption {
      type = lib.types.attrsOf machineOptions;
      default = { };
      description = "Machines for NixOS, home-manager, and nix-darwin.";
    };

    # Internal metadata surface consumed by `devenv machines deploy` in the
    # Rust CLI. Separate from `machines` so that we can eval it cheaply in
    # one call without forcing `build.*` (which would trigger disko/facter
    # input-missing errors on unrelated machines) and without trying to
    # serialise user-supplied NixOS module functions through `devenv eval`.
    machinesMeta = lib.mkOption {
      visible = false;
      type = lib.types.attrsOf (lib.types.submodule {
        options = {
          system = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            description = "Deployment system, or null for an unselected multi-system image machine.";
          };
          systems = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            description = "Image target systems.";
          };
          imageFormats = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            description = "Configured image formats.";
          };
          target = lib.mkOption {
            description = "Machine SSH target copied into CLI metadata.";
            type = lib.types.submodule {
              options = {
                system = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  description = "Explicit image deployment system.";
                };
                image = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  description = "Explicit image deployment format.";
                };
                host = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  description = "SSH host copied into CLI metadata.";
                };
                sshOpts = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  description = "SSH options copied into CLI metadata.";
                };
              };
            };
          };
          hasNixos = lib.mkOption {
            type = lib.types.bool;
            description = "Whether the machine defines a NixOS role.";
          };
          hasNixDarwin = lib.mkOption {
            type = lib.types.bool;
            description = "Whether the machine defines a nix-darwin role.";
          };
          hasHomeManager = lib.mkOption {
            type = lib.types.bool;
            description = "Whether the machine defines a home-manager role.";
          };
          kexecImage = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            description = "Kexec image override copied into CLI metadata.";
          };
          kexecPostSshPort = lib.mkOption {
            type = lib.types.nullOr lib.types.port;
            description = "Post-kexec SSH port copied into CLI metadata.";
          };
          copyHostKeys = lib.mkOption {
            type = lib.types.bool;
            description = "Whether install should preserve SSH host keys.";
          };
          secretspec = lib.mkOption {
            description = "SecretSpec bootstrap execution metadata.";
            type = lib.types.submodule {
              options = {
                execution = lib.mkOption {
                  type = lib.types.enum [ "local" "target" ];
                  description = "Where bootstrap values are resolved.";
                };
                provider = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  description = "Target-side SecretSpec provider override.";
                };
                profile = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  description = "Target-side SecretSpec profile override.";
                };
              };
            };
          };
          # Only SecretSpec names and target metadata cross the Nix/Rust
          # boundary. Values stay either in the CLI's resolved state or on
          # the installer, according to the selected execution mode.
          secrets = lib.mkOption {
            type = lib.types.listOf lib.types.attrs;
            description = "Normalized SecretSpec bootstrap references for CLI consumption.";
          };
          # extraFiles.source and encryptionKeys values are resolved to
          # absolute filesystem path strings by `resolveInstallPath`. They
          # never enter `/nix/store` — critical for LUKS keys and age
          # identities.
          extraFiles = lib.mkOption {
            type = lib.types.attrsOf lib.types.attrs;
            description = "Normalized install-time extra files for CLI consumption.";
          };
          encryptionKeys = lib.mkOption {
            type = lib.types.attrsOf lib.types.str;
            description = "Normalized install-time encryption keys for CLI consumption.";
          };
        };
      });
      internal = true;
      default = { };
      description = "Metadata surface for `devenv machines` CLI consumption. Internal.";
    };
  };

  config.machinesMeta = lib.mapAttrs
    (_name: m: {
      system =
        if m.images == { } then m.system
        else if m.target.system != null then m.target.system
        else if builtins.length m.systems == 1 then builtins.head m.systems
        else null;
      inherit (m) systems;
      imageFormats = builtins.attrNames m.images;
      target = { inherit (m.target) host sshOpts system image; };
      hasNixos = m.nixos != null;
      hasNixDarwin = m.nix-darwin != null;
      hasHomeManager = m.home-manager != null;
      kexecImage = m.install.kexec.image;
      kexecPostSshPort = m.install.kexec.postSshPort;
      copyHostKeys = m.install.copyHostKeys;
      secretspec = {
        inherit (m.install.secretspec) execution;
        provider =
          if m.install.secretspec.execution == "target" then
            m.install.secretspec.provider
          else
            outerConfig.secretspec.provider;
        profile =
          if m.install.secretspec.execution == "target" then
            m.install.secretspec.profile
          else
            outerConfig.secretspec.profile;
      };
      secrets = lib.mapAttrsToList
        (target: secret: secret // { inherit target; })
        m.install.secrets;
      extraFiles = lib.mapAttrs
        (_path: f: {
          source = resolveInstallPath f.source;
          inherit (f) owner mode;
        })
        m.install.extraFiles;
      encryptionKeys = lib.mapAttrs (_path: src: resolveInstallPath src) m.install.encryptionKeys;
    })
    config.machines;
}
