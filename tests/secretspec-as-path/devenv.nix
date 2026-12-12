{ config, pkgs, ... }:

{
  # The .env file feeds secretspec's dotenv provider, not the dotenv integration.
  dotenv.disableHint = true;

  outputs.test-tools = pkgs.buildEnv {
    name = "secret-lease-test-tools";
    paths = [
      pkgs.coreutils
      pkgs.direnv
      pkgs.zsh
      pkgs.fish
      pkgs.python3
    ];
  };

  env.TLS_KEY_PATH = config.secretspec.secrets.TLS_KEY or "";

  processes.secret-reader.exec = ''
    sleep 1
    test "$(cat "$TLS_KEY_PATH")" = "production-key"
    printf '%s\n' "$$" > "${config.devenv.root}/daemon-reader-pid"
    printf '%s\n' "$TLS_KEY_PATH" > "${config.devenv.root}/daemon-key-path"
    exec sleep infinity
  '';
}
