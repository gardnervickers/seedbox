# seedbox-bench's measurement-only guest programs (DESIGN §8: timing never
# lives in test trees). Static, for the guest architecture of `pkgs`; the
# output is one flat directory that the runner's --fixtures names and that
# every launch places at /bench. Built like pv-test-fixtures.nix.
#   gpb           fib, indirect, exec (sv-perf-loop gpb)
#   ret           shadow-stack return chains A-G, fibA/fibC, walk (AArch64)
#   flushbench    one IC IVAU flush, empty or live, with parked peers
#   go-work       Go JSON + regex + file I/O; `go-work 0` is a Go start
#   nop           the static program `exec` spawns
#   nop-dyn, sh   a glibc-linked no-op (`exec-dyn`) and dash (`exec-sh`), with
#                 their interpreter and libraries beside them in /bench
#   g1-exclusive  guard G1: exclusive updates at budget 1 with threads
{ pkgs }:
let
  inherit (pkgs) lib;
  platform = pkgs.stdenv.hostPlatform;
  triple = if platform.isAarch64 then "aarch64-linux-musl" else "x86_64-linux-musl";
  gnu = if platform.isAarch64 then "aarch64-linux-gnu" else "x86_64-linux-gnu";
  loader = if platform.isAarch64 then "ld-linux-aarch64.so.1" else "ld-linux-x86-64.so.2";
  goarch = if platform.isAarch64 then "arm64" else "amd64";
in pkgs.stdenvNoCC.mkDerivation {
  pname = "seedbox-bench-fixtures";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./fixtures;
    fileset = ./fixtures;
  };
  nativeBuildInputs = [ pkgs.zig pkgs.go pkgs.patchelf ];
  dontConfigure = true;
  dontStrip = true;
  # Keep the /bench run path, which the build sandbox does not have.
  dontPatchELF = true;
  buildPhase = ''
    export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-global" ZIG_LOCAL_CACHE_DIR="$TMPDIR/zig-local"
    export HOME="$TMPDIR" GOCACHE="$TMPDIR/go-cache" GOFLAGS=-trimpath CGO_ENABLED=0 GOOS=linux GOARCH=${goarch}
    cc() { zig cc -target ${triple} -O2 -static "$@"; }
    cc gpb.c -o gpb
    # The return chains are AArch64 assembly.
    ${lib.optionalString platform.isAarch64 "cc ret.c chain.S -o ret"}
    cc -pthread flushbench.c -o flushbench
    cc nop.c -o nop
    # Dynamic programs: interpreter and libraries in /bench, so the guest
    # needs no root filesystem of its own (the loader shape of most images).
    zig cc -target ${gnu} -O2 nop.c -o nop-dyn
    cp ${pkgs.dash}/bin/dash sh
    chmod u+w sh
    for f in nop-dyn sh; do
      patchelf --set-interpreter /bench/${loader} --set-rpath /bench "$f"
    done
    mkdir dyn
    cp ${pkgs.glibc}/lib/${loader} dyn/
    # Libraries of the programs and of their libraries, two levels deep.
    for lib in $(patchelf --print-needed nop-dyn sh | sort -u) \
        $(patchelf --print-needed ${pkgs.libedit}/lib/libedit.so.0 | sort -u); do
      [ -e "dyn/$lib" ] && continue
      found=""
      for d in ${pkgs.glibc}/lib ${pkgs.libedit}/lib ${pkgs.ncurses}/lib; do
        if [ -e "$d/$lib" ]; then cp -L "$d/$lib" dyn/; found=1; break; fi
      done
      [ -n "$found" ] || { echo "no $lib for the dynamic fixtures"; exit 1; }
    done
    chmod u+w dyn/*
    # A library's own run path names the store; DT_RUNPATH is not inherited.
    for f in dyn/*.so.*; do
      [ "$f" = dyn/${loader} ] || patchelf --set-rpath /bench "$f"
    done
    cc -pthread g1-exclusive.c -o g1-exclusive
    (cd go-work && go build -ldflags=-buildid= -o ../go-work-bin .)
  '';
  installPhase = ''
    mkdir -p "$out"
    cp gpb flushbench nop nop-dyn sh g1-exclusive ${lib.optionalString platform.isAarch64 "ret"} "$out/"
    cp dyn/* "$out/"
    cp go-work-bin "$out/go-work"
  '';
}
