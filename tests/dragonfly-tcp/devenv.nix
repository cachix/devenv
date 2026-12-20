{ pkgs, ... }:

{
  packages = [ pkgs.redis ];

  services.dragonfly = {
    enable = true;
    port = 6379;
  };
}
