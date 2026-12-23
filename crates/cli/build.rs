fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = |name: &str| std::env::var(name).unwrap_or_default();
    // See `crates/link_args.rs`.
    if target("CARGO_CFG_TARGET_OS") == "macos" {
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
    // The MSVC default 1 MiB stack can overflow on the main thread before
    // Setup runs. Use the Windows CLI's PE reserve and commit sizes.
    if target("CARGO_CFG_TARGET_OS") == "windows" && target("CARGO_CFG_TARGET_ENV") == "msvc" {
        println!("cargo:rustc-link-arg-bin=claude=/STACK:18874368,2097152");
    }
}
