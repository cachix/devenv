{
  env = {
    HAS_SYSTEM = if builtins ? currentSystem then "yes" else "no";
    HAS_TIME = if builtins ? currentTime then "yes" else "no";
    PROBE = builtins.getEnv "DEVENV_PURITY_PROBE";
    LOCAL = builtins.readFile ./marker;
  };
}
