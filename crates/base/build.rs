//! Gives the `cfg(test)` helpers of this library to the tests of the crates
//! that link it.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_FEATURE_TEST_SUPPORT").is_some() {
        println!("cargo:rustc-cfg=test");
    }
}
