//! The build script of every crate that links `mikmik_core`. Cargo passes a
//! library's `rustc-link-lib` on to these crates, but not its `rustc-link-arg`.

fn main() {
    println!("cargo:rerun-if-changed=../link_args.rs");
    // The Computer Use bridge links ScreenCaptureKit weakly.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
}
