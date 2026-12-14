{ pkgs, ... }:

{
  packages = [ pkgs.redis ];

  services.dragonfly.enable = true;
}
