{
  languages.verilog = {
    enable = true;
    lsp.enable = false;
  };

  enterTest = ''
    if ! command -v verilator >/dev/null; then
      echo "ERROR: verilator not found"
      exit 1
    fi

    verilator --binary -j 0 -Wall tests_hello_world.sv
    obj_dir/Vtests_hello_world
  '';
}
