{
  description = "Seedbox simulator: deterministic multi-VM world on KVM";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { nixpkgs, ... }:
    let
      systems = [ "aarch64-darwin" "aarch64-linux" "x86_64-linux" ];
      # Test-only SDK fixture uses the same complete wheel lock as the guest.
      # Nothing installs into the host interpreter or fetches during tests.
      minioPythonFixture = pkgs:
        let
          pins = (builtins.fromJSON (builtins.readFile ./examples/minio/inputs.lock.json)).wheels;
          wheels = map (pin: pkgs.fetchurl {
            inherit (pin) url sha256;
            name = pin.filename;
          }) pins;
        in pkgs.runCommand "seedbox-minio-python-fixture" {
          nativeBuildInputs = [ pkgs.python3 ];
        } ''
          mkdir -p "$out"
          for wheel in ${pkgs.lib.escapeShellArgs (map toString wheels)}; do
            python3 -m zipfile -e "$wheel" "$out"
          done
        '';
      shell = system:
        let
          pkgs = import nixpkgs { inherit system; };
          tcgQemu = import ./nix/tcg.nix { inherit pkgs; };
          tcgLinux = import ./nix/tcg-linux.nix { inherit pkgs; };
          checker = import ./nix/seedbox-check.nix { inherit pkgs; };
        in {
          default = pkgs.mkShell {
            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            # Provisioned before invocation: wrappers never compile or download.
            SEEDBOX_CHECK = "${checker}/bin/seedbox-check";
            SEEDBOX_MINIO_PYTHONPATH = "${minioPythonFixture pkgs}";
            SEEDBOX_TCG_LINUX = "${tcgLinux}";
            SEEDBOX_TCG_QEMU = "${tcgQemu}/bin/qemu-system-x86_64";
            SEEDBOX_TCG_FIRMWARE = "${tcgQemu}/share/qemu/qboot.rom";
            packages = with pkgs; [
              rustc cargo rustfmt clippy pkg-config stdenv.cc git
              cpio gzip curl jq python3 gnumake bc bison flex perl
              docker-client podman
              tcgQemu checker libarchive
            ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              elfutils elfutils.dev openssl.dev pkgsStatic.stdenv.cc iproute2 go util-linux patchelf
            ];
          };
        };
    in {
      devShells = nixpkgs.lib.genAttrs systems shell;
      packages = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          # The ARM64 benchmark can rebuild the dispatcher and compiler
          # independently of the test launchers and kernel.
          boundaryKernel = import ./crates/seedbox-machine/pv-kernel.nix {
            inherit pkgs;
            boundary = true;
          };
          boundaryKernelDebug = import ./crates/seedbox-machine/pv-kernel.nix {
            inherit pkgs;
            boundary = true;
            debugSanitizers = true;
          };
          boundaryHeaders = pkgs.lib.fileset.toSource {
            root = ./crates/seedbox-machine/guest/kernel/boundary;
            fileset = pkgs.lib.fileset.fileFilter (file: file.hasExt "h")
              ./crates/seedbox-machine/guest/kernel/boundary;
          };
          translatorSource = ./crates/seedbox-pv-translator;
          translatorLibrary = pkgs.lib.fileset.difference
            (pkgs.lib.fileset.fileFilter (file: file.hasExt "rs" && file.name != "tests.rs")
              (translatorSource + "/src"))
            (pkgs.lib.fileset.unions [
              (translatorSource + "/src/kernel.rs")
              (translatorSource + "/src/amd64_kernel.rs")
              (translatorSource + "/src/init.rs")
              (translatorSource + "/src/policy/tests")
            ]);
          arm64Compiler = pkgs.runCommand "seedbox-arm64-compiler" {
            nativeBuildInputs = [ pkgs.stdenv.cc pkgs.rustc pkgs.python3 ];
            translator = pkgs.lib.fileset.toSource {
              root = translatorSource;
              fileset = pkgs.lib.fileset.unions [
                translatorLibrary
                (translatorSource + "/guest")
              ];
            };
          } ''
            bash "$translator/guest/build.sh" "$translator" \
              ${boundaryHeaders} "$out" ${./crates/seedbox-machine/guest/kernel/arm64/audit.py}
          '';
          machineTcg = rec {
            qemu = import ./nix/tcg.nix { inherit pkgs; };
            kernel = import ./nix/tcg-kernel.nix { inherit pkgs; };
            guest = (import ./crates/seedbox-machine/guest.nix {
              inherit pkgs;
              withFixture = true;
            }).x86_64;
            assets = import ./crates/seedbox-machine/guest-assets.nix {
              inherit pkgs;
              kernel = "${kernel}/kernel";
              init = "${guest}/bin/init";
              # The emulated TSC under icount counts exactly 1 GHz, the guest
              # counter's nanosecond units; this states the virtual hardware
              # frequency instead of calibrating it. QEMU's LAPIC timer counts
              # the same nanoseconds before its divider, so lapic_timer_khz
              # (from the TCG kernel's patch) states its rate too.
              # The initramfs root uses guest RAM directly, without tmpfs's
              # separate quota while the boot archive is still reserved.
              commandLine = "console=ttyS0 earlycon=uart8250,io,0x3f8 rdinit=/init rootfstype=ramfs nokaslr panic=-1 tsc_early_khz=1000000 lapic_timer_khz=1000000";
              # qboot loads the kernel and the ACPI tables from fw_cfg itself,
              # so with option ROMs disabled only owned firmware runs. (The
              # microvm ACPI default, bios-microvm.bin, needs QEMU's
              # linuxboot_dma.bin option ROM to boot a kernel.)
              firmware = "${qemu}/share/qemu/qboot.rom";
            };
            testFixtures = import ./crates/seedbox-machine/tcg-test-fixtures.nix { inherit pkgs guest; };
          };
          amd64Pkgs = if pkgs.stdenv.hostPlatform.isx86_64 then pkgs else pkgs.pkgsCross.gnu64;
          amd64CommandLine = "console=ttyS0 rdinit=/init rootfstype=ramfs random.trust_cpu=off random.trust_bootloader=on panic=-1 loglevel=4";
          amd64TranslatorKernel = import ./crates/seedbox-machine/pv-kernel.nix {
            pkgs = amd64Pkgs;
            boundary = true;
          };
          guestFormatter = (import ./nix/filesystem-tools.nix {
            inherit pkgs;
          }).filesystemTools.bin;
          guestFormatterX86 = (import ./nix/filesystem-tools.nix {
            pkgs = amd64Pkgs;
          }).filesystemTools.bin;
          # One guest init for both architectures, built against the translator
          # launch rules; its fixture application serves the native suites.
          pvGuest = import ./crates/seedbox-machine/guest.nix {
            inherit pkgs;
            withFixture = true;
            pvTranslator = true;
          };
          # The complete PV asset directory Factory loads. The kernel carries
          # the translator, so `progress.tar` holds a single marker naming the
          # compiler it uses -- the AMD64 kernel's own, or the retained ARM64
          # image -- and selects the private launch record without installing
          # any runtime in the application's filesystem.
          pvAssets = { name ? "seedbox-machine-pv-guest-assets"
                     , kernel, guest, formatter, commandLine, compiler ? null }:
            let marker = if compiler == null then "amd64-kernel" else "arm64-compiler";
            in pkgs.runCommand name {} ''
              mkdir "$out"
              cp ${kernel}/kernel "$out/kernel"
              cp ${guest}/bin/init "$out/init"
              cp ${formatter}/bin/mke2fs "$out/mke2fs"
              printf %s '${commandLine}' > "$out/command-line"
              ${if compiler == null
                then "touch ${marker}"
                else "cp ${compiler}/runtime ${marker}"}
              tar --format=ustar --mtime=@0 --owner=0 --group=0 --mode=0444 \
                -cf "$out/progress.tar" ${marker}
            '';
          amd64Assets = pvAssets {
            kernel = amd64TranslatorKernel;
            guest = pvGuest.x86_64;
            formatter = guestFormatterX86;
            commandLine = amd64CommandLine;
          };
          amd64Boundary = pkgs.runCommand "seedbox-amd64-boundary" {
            # binutils reads the static-PIE fixture's ELF type back.
            nativeBuildInputs = [ pkgs.zig pkgs.binutils ];
            src = pkgs.lib.fileset.toSource {
              root = ./crates/seedbox-machine/src/pv;
              fileset = pkgs.lib.fileset.unions [
                ./crates/seedbox-machine/src/pv/guest_amd64_stats.h
                (pkgs.lib.fileset.fileFilter
                  (f: f.hasExt "c" && (pkgs.lib.hasPrefix "guest_amd64_" f.name
                                       || pkgs.lib.hasPrefix "guest_translator_" f.name))
                  ./crates/seedbox-machine/src/pv)
              ];
            };
          } ''
            mkdir "$out"
            export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-global"
            export ZIG_LOCAL_CACHE_DIR="$TMPDIR/zig-local"
            build() {
              zig cc -target x86_64-linux-musl -O2 -static -s -pthread -mno-red-zone \
                -Wall -Wextra -Werror -I${boundaryHeaders} "$1" -o "$out/$2"
            }
            for file in "$src"/guest_amd64_*.c "$src"/guest_translator_*.c; do
              name=''${file##*_}
              build "$file" "''${name%.c}"
            done
            # The process fixture also needs itself as a static PIE, which
            # applies its own relocations before any library code runs.
            # This compiler ignores -static-pie, so ask for the position
            # independence and the static link separately and check the
            # result really is one.
            zig cc -target x86_64-linux-musl -O2 -fPIE -pie -static -s -pthread \
              -mno-red-zone -Wall -Wextra -Werror -I${boundaryHeaders} \
              "$src/guest_translator_processes.c" -o "$out/processes-pie"
            test "$(readelf -h "$out/processes-pie" | awk '/Type:/ {print $2}')" = DYN
            test -z "$(readelf -l "$out/processes-pie" | grep INTERP)"
            # The public Driver test compiles its freestanding application
            # on the host before giving it to the guest.
            ln -s ${pkgs.llvmPackages.clang-unwrapped}/bin/clang "$out/clang"
            ln -s ${pkgs.llvmPackages.lld}/bin/ld.lld "$out/ld.lld"
          '';
          machinePv = rec {
            arm = pkgs.stdenv.hostPlatform.isAarch64;
            kernel = boundaryKernel;
            # Host-side inspection only: never part of the guest assets. It
            # builds the kernel without the translator, so it does not yet
            # describe the shipped image.
            kernelDebug = import ./crates/seedbox-machine/pv-kernel.nix { inherit pkgs; debug = true; };
            guest = pvGuest.${if arm then "aarch64" else "x86_64"};
            # Avoid a second, smaller tmpfs quota during initramfs unpacking;
            # the VM's configured physical RAM remains the memory limit.
            # ARM: virtio-net without TX NAPI asks for no used-buffer
            # interrupt after a transmit. The device completes frames inside
            # the kick, and every interrupt it then raised cost two more
            # trapped MMIO accesses (status, acknowledge).
            commandLine = if arm
              then "console=ttyAMA0 earlycon=pl011,0x09000000 rdinit=/init rootfstype=ramfs nokaslr nosmp maxcpus=1 random.trust_cpu=off random.trust_bootloader=on mitigations=off panic=-1 loglevel=4 virtio_net.napi_tx=0"
              else amd64CommandLine;
            assets = pvAssets {
              inherit kernel guest commandLine;
              formatter = if arm then guestFormatter else guestFormatterX86;
              compiler = if arm then arm64Compiler else null;
            };
            testFixtures = import ./crates/seedbox-machine/pv-test-fixtures.nix { inherit pkgs guest; };
          };
        in {
          tcgQemu = machineTcg.qemu;
        } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          dynamorioTestFixtures = import ./crates/seedbox-machine/dynamorio-test-fixtures.nix { inherit pkgs; };
          dynamorioDebugTestFixtures = import ./crates/seedbox-machine/dynamorio-test-fixtures.nix { inherit pkgs; debug = true; };
          machineTcgAssets = machineTcg.assets;
          # The x86-64 PV guest, also available to Linux AArch64 cross-builders
          # for guest tests; on an x86-64 host it is machinePvAssets itself.
          machinePvAssetsX86 = amd64Assets;
          machinePvBoundaryX86 = amd64Boundary;
          machineTcgTestFixtures = machineTcg.testFixtures;
          # These executables run INSIDE the configured Linux guest. TCG always
          # needs x86-64, including when its QEMU host is AArch64.
          # Host-side guest kernel analyzer for tools/guest-inspect.
          drgn = import ./tools/guest-inspect/drgn.nix { inherit pkgs; };
          machineGuestFormatter = guestFormatter;
          machineGuestFormatterX86 = guestFormatterX86;
        } // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.isAarch64 || pkgs.stdenv.hostPlatform.isx86_64) {
          # seedbox-machine's own native PV guest inputs, for this host's architecture.
          machinePvAssets = machinePv.assets;
          machinePvTestFixtures = machinePv.testFixtures;
          # seedbox-bench's measurement-only guest programs (bench/fixtures).
          benchFixtures = import ./bench/fixtures.nix { inherit pkgs; };
        } // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.isLinux && pkgs.stdenv.hostPlatform.isx86_64) {
          machinePvBoundary = amd64Boundary;
        } // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.isLinux && pkgs.stdenv.hostPlatform.isAarch64) {
          # The shipped assets with the sanitizer/lockdep kernel instead, for
          # the boundary runner's debug mode. Never part of a normal build.
          machinePvAssetsDebug = pvAssets {
            name = "seedbox-machine-pv-guest-assets-debug";
            kernel = boundaryKernelDebug;
            guest = machinePv.guest;
            formatter = guestFormatter;
            commandLine = machinePv.commandLine;
            compiler = arm64Compiler;
          };
          # Test-only kernel, launcher and template, separate from normal PV assets.
          machinePvBoundary = let
            probe = pkgs.runCommand "seedbox-arm64-probe" {
              nativeBuildInputs = [ pkgs.stdenv.cc pkgs.rustc ];
              translator = pkgs.lib.fileset.toSource {
                root = translatorSource;
                fileset = pkgs.lib.fileset.unions [
                  translatorLibrary
                  (translatorSource + "/examples/boundary")
                ];
              };
              exclusives = ./harness/acceptance/images/exclusives;
            } ''
              mkdir "$out"
              cp ${arm64Compiler}/runtime "$out/runtime"
              cp "$out/runtime" .
              cc -nostdlib -static -no-pie -Wl,-s,-e,_start \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/tests/fixtures/pv-dynamic-init.S} -o "$out/supervisor"
              cc -nostdlib -static -no-pie -Wl,-s,-e,_start \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/tests/fixtures/pv-dynamic.S} -o "$out/app"
              cc -nostdlib -static -no-pie -Wl,-s,-e,_start \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/tests/fixtures/pv-dynamic-charges.S} -o "$out/charges"
              for scenario in epoch overlap consume discard fault; do
                cc -nostdlib -static -no-pie -Wl,-s,-e,_start \
                  "$exclusives/exclusive-$scenario.S" -o "$out/$scenario"
              done
              cc -nostdlib -static -no-pie -Wl,-s,-e,_start -Wa,--defsym,PAIR=1 \
                "$exclusives/exclusive-fault.S" -o "$out/fault-pair"
              cc -O2 -Wall -Wextra -Werror -static -L${pkgs.glibc.static}/lib \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/tests/fixtures/pv-dynamic-mappings.c} -o "$out/mappings"
              cc -O2 -Wall -Wextra -Werror -pthread -static -L${pkgs.glibc.static}/lib \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/src/pv/guest_translator_transitions.c} -o "$out/transitions"
              cc -O2 -Wall -Wextra -Werror -pthread -static -L${pkgs.glibc.static}/lib \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/src/pv/guest_translator_registers.c} -o "$out/registers"
              cc -O2 -Wall -Wextra -Werror -pthread -static -L${pkgs.glibc.static}/lib \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/src/pv/guest_translator_processes.c} -o "$out/processes"
              cc -O2 -Wall -Wextra -Werror -pthread -static -L${pkgs.glibc.static}/lib \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/src/pv/guest_translator_pid1.c} -o "$out/pid1"
              # The same source as a static PIE, which applies its own
              # relocations before any library code runs.
              cc -O2 -Wall -Wextra -Werror -pthread -static-pie -fPIE \
                -L${pkgs.glibc.static}/lib -I${boundaryHeaders} \
                ${./crates/seedbox-machine/src/pv/guest_translator_processes.c} \
                -o "$out/processes-pie"
              test "$(readelf -h "$out/processes-pie" | awk '/Type:/ {print $2}')" = DYN
              cc -O2 -static -pthread -L${pkgs.glibc.static}/lib \
                "$exclusives/jit-pages.c" -o "$out/jit-pages"
              # Drop local symbols, including the assembler's temporary filename.
              cc -nostdlib -static -no-pie -Wl,-s,-e,_start,-z,max-page-size=4096 \
                -I${boundaryHeaders} \
                ${./crates/seedbox-machine/tests/fixtures/pv-boundary.S} -o "$out/template"
              test "$(objdump -h "$out/template" | awk '$2 == ".text" {print $6}')" = 00001000
              rustc --edition=2021 -O --crate-type=rlib --crate-name=seedbox_pv_translator \
                "$translator/src/lib.rs"
              rustc --edition=2021 -O -C panic=abort -C strip=symbols -C target-feature=+crt-static \
                -L native=${pkgs.glibc.static}/lib --extern seedbox_pv_translator=libseedbox_pv_translator.rlib \
                "$translator/examples/boundary/main.rs" -o "$out/init"
            '';
          in pkgs.runCommand "seedbox-arm64-boundary" {} ''
            mkdir "$out"
            cp ${probe}/* ${boundaryKernel}/kernel "$out/"
          '';
          # The shipped PV kernel's vmlinux with DWARF, for tools/guest-inspect.
          machinePvKernelDebug = machinePv.kernelDebug;
        }
        );
    };
}
