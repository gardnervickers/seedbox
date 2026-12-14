{ pkgs, debug ? false }:
let
  source = ../../vendor/dynamorio;
in
assert pkgs.lib.assertMsg (builtins.pathExists (source + "/CMakeLists.txt"))
  "DynamoRIO submodule missing; run bash tools/bootstrap-submodules.sh, then build with a git+file reference containing ?submodules=1.";
pkgs.stdenv.mkDerivation {
  pname = "seedbox-dynamorio${pkgs.lib.optionalString debug "-debug"}";
  version = "11.3.0-1";
  # Downstream test edits do not change the SDK/runtime build inputs.
  src = pkgs.lib.cleanSourceWith {
    src = source;
    filter = path: type:
      path != toString (source + "/seedbox-tests") && pkgs.lib.cleanSourceFilter path type;
  };
  # Builds outside a Nix sandbox (the Mac builder) run in a random directory,
  # which DR's __FILE__ strings and debug information would otherwise record.
  preConfigure = ''
    export NIX_CFLAGS_COMPILE="''${NIX_CFLAGS_COMPILE-} -ffile-prefix-map=$NIX_BUILD_TOP=/build"
  '';
  # Export the public SDK and runtime from one configuration. drsyms needs
  # optional elfutils sources and is not used by the packaged clients.
  postPatch = ''
    substituteInPlace ext/CMakeLists.txt \
      --replace-fail 'add_subdirectory(drsyms)' '# drsyms is not packaged'
    # The AArch64 codec generator and order check run Python scripts by
    # their /usr/bin/env shebangs when CMake's PYTHON3_EXECUTABLE is unset,
    # and the Linux build sandbox has no /usr/bin/env.
    patchShebangs make core/ir/aarch64
  '';
  nativeBuildInputs = with pkgs.buildPackages; [ cmake ninja perl python3 ];
  # Block building calls small exported IR queries for every instruction.
  # GCC will not inline an exported function of a PIC library under its
  # default semantic interposition, but the core links -Bsymbolic, so none
  # of them can be interposed.
  env.NIX_CFLAGS_COMPILE = "-fno-semantic-interposition";
  cmakeFlags = [
    "-DCMAKE_BUILD_TYPE=${if debug then "Debug" else "RelWithDebInfo"}"
    "-DREADELF_EXECUTABLE=${pkgs.stdenv.cc.bintools}/bin/${pkgs.stdenv.cc.targetPrefix}readelf"
    "-DCMAKE_ASM_COMPILER=${pkgs.stdenv.cc.bintools}/bin/${pkgs.stdenv.cc.targetPrefix}as"
    # Upstream compiles C as gnu99 but probes types before setting that flag.
    # GCC 16 defaults to C23, whose built-in bool would misconfigure the core.
    "-DCMAKE_C_FLAGS=-std=gnu99"
    # The AArch64 codec scripts use this spelling; find_package(Python3) sets
    # Python3_EXECUTABLE, so without it CMake would exec the scripts directly.
    "-DPYTHON3_EXECUTABLE=${pkgs.buildPackages.python3}/bin/python3"
    "-DBUILD_TESTS=OFF"
    "-DBUILD_SAMPLES=OFF"
    "-DBUILD_CLIENTS=OFF"
    "-DBUILD_EXT=ON"
    "-DBUILD_DOCS=OFF"
  ];
  # Install the generated SDK export alongside every library it references;
  # consumers must never combine release archive headers with this source ABI.
  installPhase = ''
    runHook preInstall
    cmake --install .
    runHook postInstall
  '';
}
