// claude-rust: the reference's embedded ripgrep reports its build revision
// as `1ed812db0c` (`ripgrep 14.1.1 (rev 1ed812db0c)`, win32-x64 @105603989);
// a vendored copy has no git checkout to ask, so the revision is fixed here.
// The Windows manifest step of upstream's build.rs applies to the `rg`
// binary only, which this library build does not produce.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=RIPGREP_BUILD_GIT_HASH=1ed812db0c");
}
