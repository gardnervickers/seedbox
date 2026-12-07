# seedbox-bench's measurement-only guest programs (DESIGN §8: timing never
# lives in test trees). Static, for the guest architecture of `pkgs`; the
# output is one flat directory that the runner's --fixtures names and that
# every launch places at /bench. Built like pv-test-fixtures.nix.
#   gpb           fib, indirect, exec (sv-perf-loop gpb)
#   ret           shadow-stack return chains A-G, fibA/fibC, walk (AArch64)
#   flushbench    one IC IVAU flush, empty or live, with parked peers
#   go-work       Go JSON + regex + file I/O; `go-work 0` is a Go start
#   nop           the static program `exec` spawns
#   g1-exclusive  guard G1: exclusive updates at budget 1 with threads
{ pkgs }:
let
  inherit (pkgs) lib;
  platform = pkgs.stdenv.hostPlatform;
  triple = if platform.isAarch64 then "aarch64-linux-musl" else "x86_64-linux-musl";
  goarch = if platform.isAarch64 then "arm64" else "amd64";
in pkgs.stdenvNoCC.mkDerivation {
  pname = "seedbox-bench-fixtures";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./fixtures;
    fileset = ./fixtures;
  };
  nativeBuildInputs = [ pkgs.zig pkgs.go ];
  dontConfigure = true;
  dontStrip = true;
  buildPhase = ''
    export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-global" ZIG_LOCAL_CACHE_DIR="$TMPDIR/zig-local"
    export HOME="$TMPDIR" GOCACHE="$TMPDIR/go-cache" GOFLAGS=-trimpath CGO_ENABLED=0 GOOS=linux GOARCH=${goarch}
    cc() { zig cc -target ${triple} -O2 -static "$@"; }
    cc gpb.c -o gpb
    # The return chains are AArch64 assembly.
    ${lib.optionalString platform.isAarch64 "cc ret.c chain.S -o ret"}
    cc -pthread flushbench.c -o flushbench
    cc nop.c -o nop
    cc -pthread g1-exclusive.c -o g1-exclusive
    (cd go-work && go build -ldflags=-buildid= -o ../go-work-bin .)
  '';
  installPhase = ''
    mkdir -p "$out"
    cp gpb flushbench nop g1-exclusive ${lib.optionalString platform.isAarch64 "ret"} "$out/"
    cp go-work-bin "$out/go-work"
  '';
}
