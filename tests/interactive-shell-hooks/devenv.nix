{ pkgs, ... }:

{
  packages = [
    pkgs.zsh
    pkgs.fish
  ];

  interactiveShell.bash = "echo INTERACTIVE_BASH";
  interactiveShell.zsh = "echo INTERACTIVE_ZSH";
  interactiveShell.fish = "echo INTERACTIVE_FISH";

  starship.enable = true;
  starship.config.enable = true;
  starship.config.settings = {
    format = "$shell";
    shell = {
      disabled = false;
      format = "$indicator";
      bash_indicator = "STARSHIP_IN_BASH ";
      zsh_indicator = "STARSHIP_IN_ZSH ";
      fish_indicator = "STARSHIP_IN_FISH ";
    };
  };
}
