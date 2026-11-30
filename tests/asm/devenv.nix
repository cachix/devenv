{
  languages.asm = {
    enable = true;
    x86_64.nasm.enable = true;
  };
  enterTest = ''
    if ! command -v nasm >/dev/null; then
      echo "ERROR: nasm not found"
    fi
    if ! command -v asm-lsp >/dev/null; then
      echo "ERROR: asm-lsp not found"
      exit 1
    fi

    nasm -f elf64 test_hello_world.asm -o test_hello_world.o
    ld test_hello_world.o -o test_hello_world
    ./test_hello_world
  '';
}
