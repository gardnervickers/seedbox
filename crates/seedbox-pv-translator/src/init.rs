//! Freestanding entry point for the opt-in ARM64 guest init.
#![no_std]
pub mod launch;

// SAFETY: guest_application.c supplies a complete header and two distinct
// output fields. Only this object defines the symbol in the static guest.
#[unsafe(no_mangle)]
pub extern "C" fn sbx_decode_launch(header: &[u8; 16], period: &mut u32, size: &mut u32) -> bool {
    let Some(launch) = launch::Launch::decode(header) else {
        return false;
    };
    *period = launch.period();
    *size = launch.image_size();
    true
}
