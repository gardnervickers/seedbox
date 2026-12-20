//! Freestanding entry point for the opt-in PV guest init.
#![no_std]
pub mod launch;

// SAFETY: guest_application.c supplies a complete header and two distinct
// output fields. Only this object defines the symbol in the static guest.
#[unsafe(no_mangle)]
pub extern "C" fn sbx_decode_launch(header: &[u8; 16], period: &mut u32, size: &mut u32) -> bool {
    #[cfg(target_arch = "aarch64")]
    let decoded = launch::Launch::decode(header);
    #[cfg(target_arch = "x86_64")]
    let decoded = launch::Launch::decode_amd64(header);
    let Some(launch) = decoded else {
        return false;
    };
    *period = launch.period();
    *size = launch.image_size();
    true
}
