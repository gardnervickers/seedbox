#!/usr/bin/env bash
# Compile a scalar, freestanding kernel object. Reuse the normal AMD64 PV
# build, configuration checks and final vmlinux instruction audit.
set -euo pipefail
archive=$1
base=$2
boundary=$3
policy=$4
mkdir inputs
cp "$base"/* inputs/
mv inputs/apply.py inputs/base.py
cp "$boundary"/{amd64.c,amd64.h,sb_text.c,sb_text.h,sb_text.py,dcache.py,io_uring.py} inputs/
cp "$boundary/amd64.py" inputs/apply.py

# This target has the kernel code model, soft-float ABI and no red zone.
# Build its two core crates from the same pinned toolchain on either host.
target=(--target x86_64-unknown-none --crate-type rlib -O -C panic=abort)
RUSTC_BOOTSTRAP=core rustc "${target[@]}" --edition=2024 --crate-name core \
  "$RUST_SRC_PATH/core/src/lib.rs" -o libcore.rlib
RUSTC_BOOTSTRAP=compiler_builtins rustc "${target[@]}" --edition=2024 \
  --crate-name compiler_builtins --extern core=libcore.rlib --cfg 'feature="compiler-builtins"' \
  "$RUST_SRC_PATH/compiler-builtins/compiler-builtins/src/lib.rs" -o libcompiler_builtins.rlib
# Request direct, link-time-resolved memory calls. The kernel has no GOT.
RUSTC_BOOTSTRAP=sb_amd64 rustc "${target[@]}" --edition=2021 --crate-name sb_amd64 \
  --extern core=libcore.rlib --extern compiler_builtins=libcompiler_builtins.rlib \
  --emit=obj -Z plt=yes -C relocation-model=static -C force-frame-pointers=yes \
  -C force-unwind-tables=no "$policy/amd64_kernel.rs" -o policy.o
echo 'SECTIONS { .text : { *(.text .text.*) } /DISCARD/ : { *(.eh_frame) } }' > policy.lds
"${CROSS_COMPILE}ld" -r -T policy.lds policy.o -o inputs/sb_amd64.o_shipped
"${CROSS_COMPILE}nm" -u inputs/sb_amd64.o_shipped | awk '{print $NF}' > imports
if grep -Fvx -f "$boundary/amd64.imports" imports; then
  echo "unexpected AMD64 translator import" >&2
  exit 1
fi
"$TARGET_OBJDUMP" -d --no-show-raw-insn inputs/sb_amd64.o_shipped > instructions
if grep -Ei '%([xyz]mm|mm|st|k[0-7])|[[:space:]](vzero(all|upper)|f(n?init|ld[a-z0-9]*|n?st[a-z0-9]*|wait|nclex|x(save|rstor)[a-z0-9]*)|[a-z]*x(save|rstor)[a-z0-9]*|ldmxcsr|stmxcsr|emms|rdtsc[p]?|rdpid|rdpmc|rdrand|rdseed)\b' instructions; then
  echo "unexpected SIMD, x87, hardware clock or entropy in AMD64 kernel adapter" >&2
  exit 1
fi
bash "$base/build.sh" "$archive" "$PWD/inputs" "$out"
