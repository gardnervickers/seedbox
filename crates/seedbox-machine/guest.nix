# Private, static Linux guest helpers. Import with the project's pinned nixpkgs:
#   import ./guest.nix { pkgs = import nixpkgs { system = "aarch64-linux"; }; }
# (or x86_64-linux for the x86-64 PV guest).
# Build on Linux (including the project's persistent Nix container on macOS).
# Each result provides bin/init and lib/libseedbox-guest.a. Its mkInitramfs
# passthru accepts a target-architecture static /application executable.
{ pkgs, withInit ? true, withFixture ? false, pvTranslator ? false }:
let
  inherit (pkgs) lib;
  dynamicHeader = lib.fileset.toSource {
    root = ./guest/kernel/boundary;
    fileset = lib.fileset.unions [
      ./guest/kernel/boundary/dynamic.h
      ./guest/kernel/boundary/amd64.h
    ];
  };
  launch = lib.fileset.toSource {
    root = ../seedbox-pv-translator/src;
    fileset = lib.fileset.unions [
      ../seedbox-pv-translator/src/init.rs
      ../seedbox-pv-translator/src/launch.rs
    ];
  };
  sources = lib.fileset.toSource {
    root = ./src/pv;
    fileset = lib.fileset.fileFilter (file: file.hasExt "c" || file.hasExt "h") ./src/pv;
  };
  make = target: triple: machine:
    let
      helper = pkgs.stdenvNoCC.mkDerivation {
        pname = "seedbox-machine-guest-${target}";
        version = "0.1.0";
        src = sources;
        # llvm-objcopy reads both guest architectures on either build host.
        nativeBuildInputs = [ pkgs.zig pkgs.binutils pkgs.llvmPackages.llvm ]
          ++ lib.optional pvTranslator (if target == "x86_64" && pkgs.stdenv.hostPlatform.isAarch64
            then pkgs.pkgsCross.gnu64.rustc
            else if target == "aarch64" && pkgs.stdenv.hostPlatform.isx86_64
            then pkgs.pkgsCross.aarch64-multiplatform.rustc
            else pkgs.rustc);
        dontConfigure = true;
        dontStrip = true;
        buildPhase = ''
          runHook preBuild
          export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-global"
          export ZIG_LOCAL_CACHE_DIR="$TMPDIR/zig-local"
          # Builds outside a Nix sandbox (the Mac builder) run in a random
          # directory. Record the sandbox's /build instead.
          flags="-target ${triple} -std=c11 -O2 -Wall -Wextra -Werror -ffile-prefix-map=$NIX_BUILD_TOP=/build"
          ${lib.optionalString pvTranslator ''
            flags="$flags -DSBX_PV_TRANSLATOR -I${dynamicHeader}"
            rustc --edition=2021 --target ${target}-unknown-linux-gnu --crate-name sb_launch --crate-type lib --emit=obj \
              -O -C panic=abort ${launch}/init.rs -o sb_launch.o
          ''}
          zig cc $flags -c guest_supervisor.c -o guest_supervisor.o
          zig cc $flags -c guest_service.c -o guest_service.o
          zig cc $flags -c guest_oracle.c -o guest_oracle.o
          zig cc $flags -c guest_properties.c -o guest_properties.o
          zig cc $flags -c guest_application.c -o guest_application.o
          zig ar rcs libseedbox-guest.a guest_supervisor.o guest_service.o guest_oracle.o guest_properties.o guest_application.o
          ${lib.optionalString pvTranslator "zig ar rcs libseedbox-guest.a sb_launch.o"}
        '' + lib.optionalString withInit ''
          zig cc $flags -static guest_service_init.c libseedbox-guest.a -o init.debug
          # zig's own libc objects record the build directory in their debug
          # information, which no prefix map reaches. Keep the symbols only.
          llvm-objcopy --strip-debug init.debug init
          # Check the linked target and reject accidental dynamic libc inputs.
          bash ${./guest-static-elf.sh} init '${machine}'
        '' + lib.optionalString withFixture ''
          zig cc $flags -static guest_service_fixture.c -o application.debug
          llvm-objcopy --strip-debug application.debug application
          bash ${./guest-static-elf.sh} application '${machine}'
        '' + ''
          runHook postBuild
        '';
        installPhase = ''
          runHook preInstall
          mkdir -p "$out/lib" "$out/include"
          cp libseedbox-guest.a "$out/lib/"
          cp guest_supervisor.h guest_service.h guest_oracle.h guest_properties.h guest_application.h "$out/include/"
        '' + lib.optionalString withInit ''
          mkdir -p "$out/bin"
          cp init "$out/bin/init"
        '' + lib.optionalString withFixture ''
          mkdir -p "$out/bin"
          cp application "$out/bin/application"
        '' + ''
          runHook postInstall
        '';
        passthru.mkInitramfs = { application, base ? null }:
          assert withInit;
          pkgs.runCommand "seedbox-machine-initramfs-${target}" {
            nativeBuildInputs = [ pkgs.python3 ];
          } ''
            python3 ${./guest-initramfs.py} \
              --init ${helper}/bin/init --application ${application} \
              ${lib.optionalString (base != null) "--base ${base}"} --output "$out"
          '';
      };
    in helper;
in {
  aarch64 = make "aarch64" "aarch64-linux-musl" "AArch64";
  x86_64 = make "x86_64" "x86_64-linux-musl" "X86-64";
}
