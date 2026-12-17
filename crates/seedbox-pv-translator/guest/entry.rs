//! Freestanding Linux/AArch64 miss handler. The dispatcher supplies a fresh
//! private stack and an aligned, writable compiler scratch block.
#![no_std]

use seedbox_pv_translator::block::{translate, Block};

// SAFETY: the static link has exactly one definition, called by dispatch.S.
#[unsafe(no_mangle)]
pub extern "C" fn compile(block: &mut Block, code: u64, runtime: u64) -> u32 {
    u32::from(translate(block, code, runtime).is_err())
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    // SAFETY: terminate this compiler invocation at the private exception
    // boundary. No memory, application stack or helper syscall is involved.
    unsafe { core::arch::asm!("brk #0x52f", options(noreturn, nostack)) }
}
