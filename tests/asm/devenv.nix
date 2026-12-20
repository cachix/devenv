{ pkgs, ... }:
let
  host = pkgs.stdenv.hostPlatform;
in
{
  languages.asm = {
    enable = true;
  }
  // (
    if host.isx86_64 then
      { x86_64.nasm.enable = true; }
    else if host.isAarch64 then
      { arm.enable = true; }
    else
      throw "tests/asm does not support ${host.system}"
  );

  enterTest = ''
    ${
      if host.isx86_64 then
        ''
          nasm -f elf64 test_hello_world.asm -o test_hello_world.o
          ld test_hello_world.o -o test_hello_world
        ''
      else
        ''
          cc -nostdlib -static test_hello_world_aarch64_linux.s -o test_hello_world
        ''
    }
    [[ "$(./test_hello_world)" == "Hello, World!" ]]
    asm-lsp version
  '';
}
