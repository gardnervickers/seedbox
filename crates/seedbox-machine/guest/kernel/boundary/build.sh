#!/usr/bin/env bash
# The translator kernel uses the normal ARM64 configuration and audits. Keep
# the object tree directly under the source so Kbuild records relative
# paths in its dependency files across independent Nix build directories.
set -euo pipefail
export ARCH=arm64 KBUILD_BUILD_USER=seedbox KBUILD_BUILD_HOST=seedbox KBUILD_BUILD_VERSION=1
export KBUILD_BUILD_TIMESTAMP='Thu Jan 1 00:00:00 UTC 1970'
build=$PWD/source/build
kernel_make() {
  make -s -C source O="$build" HOSTCC="$HOST_CC" HOSTCXX="$HOST_CXX" RUSTC=false "$@"
}

if [[ $1 == objects ]]; then
  mkdir source inputs
  tar -xf "$2" -C source --strip-components=1
  cp "$3"/* inputs/
  mv inputs/apply.py inputs/base.py
  cp "$4"/* inputs/
  python3 inputs/apply.py source
  kernel_make allnoconfig
  if [[ -n ${5:-} ]]; then
    source/scripts/kconfig/merge_config.sh -m -O "$build" "$build/.config" inputs/config.fragment "$5"
    kernel_make olddefconfig
    python3 inputs/check-config.py source "$5" "$build/.config"
  else
    source/scripts/kconfig/merge_config.sh -m -O "$build" "$build/.config" inputs/config.fragment
    kernel_make olddefconfig
    python3 inputs/check-config.py source inputs/config.fragment "$build/.config"
  fi
  # Kbuild's aggregate target builds the tree without the final link.
  kernel_make -j"${NIX_BUILD_CORES:-4}" vmlinux_o
  tar --sort=name --mtime=@1 --owner=0 --group=0 -cf - source | zstd -q -1 -T2 > "$out"
  exit
fi

[[ $1 == image ]]
tar --zstd -xf "$2"
kernel=source/arch/arm64/kernel
cp "$3"/{boundary,dynamic,sb_text}.c "$3/sb_text.h" "$kernel/"
cp "$3/policy.o" "$kernel/sb_policy.o_shipped"
printf '\nCFLAGS_boundary.o += -Wall -Wextra -Werror -Wshadow\nCFLAGS_dynamic.o += -Wall -Wextra -Werror -Wshadow\nCFLAGS_sb_text.o += -Wall -Wextra -Werror -Wshadow\nobj-y += boundary.o dynamic.o sb_text.o sb_policy.o\n' >> "$kernel/Makefile"
kernel_make -j"${NIX_BUILD_CORES:-4}" Image
mkdir -p "$out/licenses"
python3 "$4/audit.py" --objdump "$TARGET_OBJDUMP" source/build/vmlinux \
  source/build/arch/arm64/kernel/vdso/vdso.so.dbg | tee "$out/counter-audit.txt"
cp "$build/arch/arm64/boot/Image" "$out/kernel"
cp "$build/.config" "$out/kernel.config"
cp "$build/System.map" "$out/"
cp source/COPYING source/LICENSES/preferred/GPL-2.0 "$out/licenses/"
