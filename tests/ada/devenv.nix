{ ... }:
{
  languages.ada = {
    enable = true;
    alire.enable = true;
  };

  enterTest = ''
    GNAT_VERSION=$(gnat --version | sed -nE 's/^GNAT ([0-9.]+).*/\1/p' | head -n1)
    GPRBUILD_VERSION=$(gprbuild --version 2>/dev/null \
      | head -n1 \
      | sed -nE 's/.*GPRBUILD[^0-9]*([0-9]+(\.[0-9]+)*).*/\1/p')

    echo "GNAT: $GNAT_VERSION"
    echo "GPRbuild: $GPRBUILD_VERSION"

    alr toolchain --select gnat_external gprbuild

    gnat make test_hello_world.adb
    ./test_hello_world

    gprbuild -P ./gprbuild/gprbuild.gpr
    ./gprbuild/obj/main

    alr get -b hello
    pushd hello*
    alr run
    popd

    alr -n init --bin test_hello_with_deps > /dev/null
    cp test_hello_with_deps.adb test_hello_with_deps/src/test_hello_with_deps.adb
    alr --chdir=test_hello_with_deps with gnatcoll_minimal
    alr --chdir=test_hello_with_deps run
  '';
}
