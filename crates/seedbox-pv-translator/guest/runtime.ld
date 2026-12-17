ENTRY(_start)
SECTIONS
{
  . = 0;
  .text : { *(.text.entry) *(.text .text.*) }
  .rodata : { *(.rodata .rodata.*) }
  .unexpected : { *(.data .data.* .bss .bss.* .got .got.* .plt .plt.*) }
  ASSERT(SIZEOF(.unexpected) == 0, "runtime requires writable or relocated data")
  ASSERT(. <= 0xa000, "runtime exceeds the reserved text mapping")
  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note*) }
}
