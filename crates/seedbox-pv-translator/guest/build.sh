#!/usr/bin/env bash
# Linux AArch64 native build. No libc, loader or application TLS.
set -euo pipefail
translator=$1
headers=$2
out=$3
mkdir -p "$out"
opts=(--edition=2021 -C panic=abort -O -C no-vectorize-loops -C no-vectorize-slp
      -C relocation-model=static -C codegen-units=1)
rustc "${opts[@]}" --crate-type=rlib --crate-name=seedbox_pv_translator "$translator/src/lib.rs"
rustc "${opts[@]}" -C lto=fat --crate-type=staticlib \
  --extern seedbox_pv_translator=libseedbox_pv_translator.rlib \
  "$translator/guest/entry.rs" -o compiler.a
cc -I"$headers" -c "$translator/guest/dispatch.S" -o dispatch.o
ld --gc-sections --emit-relocs -Map runtime.map -T "$translator/guest/runtime.ld" dispatch.o compiler.a -o runtime.elf || {
  grep -A20 '^.unexpected' runtime.map
  exit 1
}
# Text is mapped at a different page-aligned address in each task.
readelf -Wr runtime.elf | awk '/R_AARCH64_/ {print $3}' | sort -u > relocations
if grep -Ev '^R_AARCH64_(CALL26|JUMP26|ADR_PREL_PG_HI21|ADD_ABS_LO12_NC|LDST(8|16|32|64)_ABS_LO12_NC|PREL32)$' relocations; then
  echo "unexpected relocation in ARM64 compiler" >&2
  exit 1
fi
objcopy -O binary runtime.elf "$out/runtime"
objdump -d --no-show-raw-insn runtime.elf |
  sed -E 's/^[[:space:]]*[0-9a-f]+://; s/[[:space:]][0-9a-f]+ <[^>]*>//g' > instructions
# The compiler has arbitrary application vector registers live at entry.
if grep -Ei '(^|[[:space:],])(v|q|s|d|h|b)[0-9]+([.,[:space:]]|$)|cnt(v|p)ct|rndr' instructions; then
  echo "unexpected vector, time or entropy access in ARM64 compiler" >&2
  exit 1
fi
