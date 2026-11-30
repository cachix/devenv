{
  languages.vhdl.enable = true;

  enterTest = ''
    if ! command -v nvc >/dev/null; then
      echo "ERROR: nvc not found"
      exit 1
    fi

    if ! command -v vhdl_ls >/dev/null; then
      echo "ERROR: vhdl-ls not found"
      exit 1
    fi

    nvc -a hello.vhdl -e hello_world -r
  '';
}
