//! Guest fixture: where Linux resumes a system call that a signal interrupted.
//!
//! Linux either leaves the application at the instruction after its system
//! call with `EINTR`, or puts it back on the system call instruction to run
//! it again. A translator that resumed at the other one would silently drop
//! or repeat a call, so every handler here compares its signal frame with the
//! one Linux defines (signal(7)).
//!
//! The host runs the same binary untranslated and translated and expects the
//! same report. It exits with 86 after naming each failed check on stderr.
//!
//! `linux.rs` holds the unsafe boundary and `cases.rs` the checks. The Nix
//! boundary builds compile this for the guest; elsewhere it is an example so
//! that the workspace's formatting and lints cover it.
#![deny(unsafe_code)]

#[cfg(target_os = "linux")]
mod cases;
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux;

fn main() {
    #[cfg(target_os = "linux")]
    cases::main();
    #[cfg(not(target_os = "linux"))]
    eprintln!("this fixture runs only in a Linux guest");
}
