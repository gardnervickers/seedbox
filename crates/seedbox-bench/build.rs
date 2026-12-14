#![allow(
    clippy::disallowed_methods,
    reason = "build script runs under cargo, not in a Seedbox process"
)]
fn main() {
    // The P adapter drives a native PV machine: the same hosts as
    // seedbox-machine-pv's crate-local `seedbox_pv` cfg.
    println!("cargo:rustc-check-cfg=cfg(seedbox_bench_pv)");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if matches!(
        (arch.as_str(), os.as_str()),
        ("aarch64", "linux" | "macos") | ("x86_64", "linux")
    ) {
        println!("cargo:rustc-cfg=seedbox_bench_pv");
    }
}
