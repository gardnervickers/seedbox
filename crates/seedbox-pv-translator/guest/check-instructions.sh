#!/usr/bin/env bash
# Neither guest code generator nor kernel policy can touch live SIMD state.
# Remove instruction addresses and branch targets such as "b8 <symbol>".
set -euo pipefail
# Apply the kernel's hardware time, entropy and timed wait rules verbatim.
python3 "$2" "$1"
objdump -d --no-show-raw-insn "$1" |
  sed -E 's/^[[:space:]]*[0-9a-f]+://; s/[[:space:]][0-9a-f]+ <[^>]*>//g' > instructions
if grep -Ei '(^|[[:space:],{])([vqsdhbzp][0-9]+|fpcr|fpsr)([.,/}[:space:]]|$)' instructions; then
  echo "unexpected vector access in $1" >&2
  exit 1
fi
