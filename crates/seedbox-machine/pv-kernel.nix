# Import with native Linux packages for the guest architecture (aarch64 or
# x86_64), or pkgsCross on Linux. The recipe follows the target platform.
#
# With `debug = true` (aarch64 only) the result is instead a vmlinux with DWARF
# for host-side inspection of the shipped kernel. It compiles the same source
# and config with -g and then checks, before it is accepted, that its loaded
# image is the shipped Image byte for byte; see guest/kernel/debug/identity.py.
# The shipped derivation is unchanged by this option.
{ pkgs, debug ? false, boundary ? false, debugSanitizers ? false }:
let
  source = builtins.fromJSON (builtins.readFile ./guest/kernel/source.json);
  archive = pkgs.fetchurl {
    url = "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${source.version}.tar.xz";
    sha256 = source.sha256;
  };
  prefix = pkgs.stdenv.cc.targetPrefix;
  platform = pkgs.stdenv.hostPlatform;
  arm64Core = pkgs.runCommand "seedbox-arm64-softfloat-core" {
    nativeBuildInputs = [ pkgs.rustc ];
    RUST_SRC_PATH = pkgs.rustPlatform.rustLibSrc;
  } ''
    mkdir "$out"
    target=(--target aarch64-unknown-none-softfloat --crate-type rlib -O -C panic=abort -C target-feature=-strict-align)
    RUSTC_BOOTSTRAP=core rustc "''${target[@]}" --edition=2024 --crate-name core \
      "$RUST_SRC_PATH/core/src/lib.rs" -o "$out/libcore.rlib"
    RUSTC_BOOTSTRAP=compiler_builtins rustc "''${target[@]}" --edition=2024 \
      --crate-name compiler_builtins --extern core="$out/libcore.rlib" \
      --cfg 'feature="compiler-builtins"' \
      "$RUST_SRC_PATH/compiler-builtins/compiler-builtins/src/lib.rs" \
      -o "$out/libcompiler_builtins.rlib"
  '';
  inputs =
    if boundary then assert platform.isAarch64 && !debug;
      pkgs.runCommand "seedbox-arm64-boundary-inputs" {
        nativeBuildInputs = [ pkgs.stdenv.cc pkgs.rustc pkgs.python3 ];
        policy = pkgs.lib.fileset.toSource {
          root = ../seedbox-pv-translator/src;
          fileset = pkgs.lib.fileset.unions [
            ../seedbox-pv-translator/src/kernel.rs
            ../seedbox-pv-translator/src/aarch64.rs
            ../seedbox-pv-translator/src/aarch64/integer.rs
            ../seedbox-pv-translator/src/aarch64/memory.rs
            ../seedbox-pv-translator/src/aarch64/system.rs
            ../seedbox-pv-translator/src/aarch64/vector.rs
            ../seedbox-pv-translator/src/block.rs
            ../seedbox-pv-translator/src/block/exclusive.rs
            ../seedbox-pv-translator/src/block/guard.rs
            ../seedbox-pv-translator/src/text.rs
            ../seedbox-pv-translator/src/launch.rs
            ../seedbox-pv-translator/src/policy/mapping.rs
            ../seedbox-pv-translator/src/policy.rs
            ../seedbox-pv-translator/src/policy/arena.rs
            ../seedbox-pv-translator/src/policy/cache.rs
            ../seedbox-pv-translator/src/policy/scratch.rs
            ../seedbox-pv-translator/src/policy/probe.rs
            ../seedbox-pv-translator/src/policy/recovery.rs
            ../seedbox-pv-translator/src/policy/runtime.rs
            ../seedbox-pv-translator/src/policy/task.rs
          ];
        };
      } ''
        mkdir "$out"
        cp ${./guest/kernel/boundary/boundary.c} "$out/boundary.c"
        cp ${./guest/kernel/boundary/dynamic.c} "$out/dynamic.c"
        cp ${./guest/kernel/boundary/sb_text.c} "$out/sb_text.c"
        cp ${./guest/kernel/boundary/sb_text.h} "$out/sb_text.h"
        # Compile the freestanding policy and Linux adapter with the soft-float
        # bare-metal target so LLVM never emits FP/SIMD instructions in EL1.
        rustc --target aarch64-unknown-none-softfloat --edition=2021 \
          --crate-name sb_policy --crate-type lib --emit=obj \
          --extern core=${arm64Core}/libcore.rlib \
          --extern compiler_builtins=${arm64Core}/libcompiler_builtins.rlib \
          -O -C panic=abort -C target-feature=-strict-align -C relocation-model=static \
          -C force-frame-pointers=yes -C force-unwind-tables=no \
          "$policy/kernel.rs" -o policy.o
        # Kbuild expects one .text section and no userspace unwind tables.
        echo 'SECTIONS { .text : { *(.text .text.*) } /DISCARD/ : { *(.eh_frame) } }' > policy.lds
        ld -r -T policy.lds policy.o -o "$out/policy.o"
        # Only the explicit Linux interface and scalar memory routines
        # may be unresolved before the final kernel link.
        nm -u "$out/policy.o" | awk '{print $NF}' > imports
        if grep -Fvx -f ${./guest/kernel/boundary/policy.imports} imports; then
          echo "unexpected Rust policy dependency" >&2
          exit 1
        fi
        bash ${../seedbox-pv-translator/guest/check-instructions.sh} "$out/policy.o" \
          ${./guest/kernel/arm64/audit.py}
      ''
    else if platform.isAarch64 then ./guest/kernel/arm64
    else if platform.isx86_64 then ./guest/kernel/x86_64
    else throw "seedbox-machine PV kernel supports aarch64 and x86_64 guests";
  attributes = {
    nativeBuildInputs = [ pkgs.stdenv.cc ] ++ (with pkgs.buildPackages; [
      python3 gnumake bc bison flex perl xz util-linux
    ]) ++ pkgs.lib.optionals platform.isx86_64 (with pkgs.buildPackages; [
      # objtool links libelf on x86.
      pkg-config elfutils.dev openssl.dev
    ]);
    CROSS_COMPILE = prefix;
    HOST_CC = "${pkgs.buildPackages.stdenv.cc}/bin/cc";
    HOST_CXX = "${pkgs.buildPackages.stdenv.cc}/bin/c++";
    TARGET_OBJDUMP = "${pkgs.stdenv.cc.bintools}/bin/${prefix}objdump";
  };
  boundaryAttributes = attributes // {
    nativeBuildInputs = attributes.nativeBuildInputs ++ [ pkgs.buildPackages.zstd ];
    # The embedded vDSO must not retain the path of the object archive
    # (or any other build output) as a userspace library search path.
    NIX_NO_SELF_RPATH = 1;
  };
  # Header and hook changes affect Linux itself. Only the final Kbuild
  # invocation sees the two adapter sources and the Rust object.
  hooks = pkgs.lib.fileset.toSource {
    root = ./guest/kernel/boundary;
    fileset = pkgs.lib.fileset.unions [
      ./guest/kernel/boundary/apply.py
      ./guest/kernel/boundary/sb_text.py
      ./guest/kernel/boundary/boundary.h
      ./guest/kernel/boundary/dynamic.h
    ];
  };
  objects = pkgs.runCommand (if debugSanitizers then "seedbox-arm64-boundary-objects-debug" else "seedbox-arm64-boundary-objects") boundaryAttributes ''
    bash ${./guest/kernel/boundary/build.sh} objects ${archive} ${./guest/kernel/arm64} ${hooks} \
      ${pkgs.lib.optionalString debugSanitizers "${./guest/kernel/boundary/debug-config.fragment}"}
  '';
  amd64Inputs = pkgs.lib.fileset.toSource {
    root = ./guest/kernel/boundary;
    fileset = pkgs.lib.fileset.unions [
      ./guest/kernel/boundary/amd64.c
      ./guest/kernel/boundary/amd64.h
      ./guest/kernel/boundary/amd64.py
      ./guest/kernel/boundary/amd64.imports
      ./guest/kernel/boundary/sb_text.c
      ./guest/kernel/boundary/sb_text.h
      ./guest/kernel/boundary/sb_text.py
    ];
  };
  amd64Policy = pkgs.lib.fileset.toSource {
    root = ../seedbox-pv-translator/src;
    fileset = pkgs.lib.fileset.unions [
      ../seedbox-pv-translator/src/amd64_kernel.rs
      ../seedbox-pv-translator/src/amd64.rs
      ../seedbox-pv-translator/src/text.rs
      (pkgs.lib.fileset.fileFilter (f: f.hasExt "rs" && f.name != "tests.rs")
        ../seedbox-pv-translator/src/amd64)
    ];
  };
  kernel = if boundary && platform.isx86_64 then assert !debug;
    # objtool and its libelf checks run on the build host. Keep the
    # unprefixed tools native even with the GNU/Linux cross-compiler.
    pkgs.buildPackages.runCommand "seedbox-amd64-translator-kernel" (attributes // {
      nativeBuildInputs = [ pkgs.buildPackages.stdenv.cc pkgs.buildPackages.rustc ]
        ++ attributes.nativeBuildInputs;
      RUST_SRC_PATH = pkgs.buildPackages.rustPlatform.rustLibSrc;
      NIX_NO_SELF_RPATH = 1;
    }) ''
      bash ${./guest/kernel/boundary/build-amd64.sh} ${archive} ${./guest/kernel/x86_64} \
        ${amd64Inputs} ${amd64Policy}
    ''
  else if boundary then pkgs.runCommand (if debugSanitizers then "seedbox-arm64-boundary-kernel-debug" else "seedbox-arm64-boundary-kernel") boundaryAttributes ''
    bash ${./guest/kernel/boundary/build.sh} image ${objects} ${inputs} ${./guest/kernel/arm64}
  '' else pkgs.runCommand "seedbox-machine-pv-kernel-${source.version}" attributes ''
    bash ${inputs}/build.sh ${archive} ${inputs} "$out"
  '';
in
if !debug then kernel
else if !platform.isAarch64 then throw "the debug PV kernel is built for aarch64 guests only"
else pkgs.runCommand "seedbox-machine-pv-kernel-debug-${source.version}" (attributes // {
  TARGET_OBJCOPY = "${pkgs.stdenv.cc.bintools}/bin/${prefix}objcopy";
}) ''
  # stdenv links with -rpath $out/lib, which the vDSO (embedded in the
  # kernel) records, so link with the shipped derivation's output path.
  for flags in ''${!NIX_LDFLAGS@}; do export "$flags=''${!flags//$out/${kernel}}"; done
  # Kbuild appends KCFLAGS to every C compilation. GCC's -g does not change
  # generated code; the identity check below holds it to that. Source paths
  # in the debug information start at /build, not the random build directory.
  export KCFLAGS="-g -fdebug-prefix-map=$PWD=/build"
  bash ${inputs}/build.sh ${archive} ${inputs} image
  mkdir "$out"
  python3 ${./guest/kernel/debug/identity.py} \
    --shipped ${kernel}/kernel --shipped-map ${kernel}/System.map \
    --built image/kernel --built-map image/System.map \
    --vmlinux build/vmlinux --objcopy "$TARGET_OBJCOPY" \
    --output "$out/vmlinux" | tee "$out/identity.txt"
  cp ${kernel}/System.map ${kernel}/kernel.config "$out/"
  cp ${kernel}/kernel "$out/Image"
''
