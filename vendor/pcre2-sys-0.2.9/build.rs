// Builds the vendored PCRE2 10.46 statically, following
// upstream/NON-AUTOTOOLS-BUILD: the configuration comes from defines rather
// than a patched config.h, and the files PCRE2 only includes from others
// (pcre2_jit_match.c, pcre2_jit_misc.c, pcre2_ucptables.c, pcre2_printint.c)
// are not compiled on their own. The JIT is on for every target: the
// reference's ugrep reports `-P:pcre2jit` on all eight of its builds.

use std::path::PathBuf;

const SOURCES: [&str; 29] = [
    "pcre2_auto_possess.c",
    "pcre2_chkdint.c",
    "pcre2_chartables.c",
    "pcre2_compile.c",
    "pcre2_compile_class.c",
    "pcre2_config.c",
    "pcre2_context.c",
    "pcre2_convert.c",
    "pcre2_dfa_match.c",
    "pcre2_error.c",
    "pcre2_extuni.c",
    "pcre2_find_bracket.c",
    "pcre2_jit_compile.c",
    "pcre2_maketables.c",
    "pcre2_match.c",
    "pcre2_match_data.c",
    "pcre2_newline.c",
    "pcre2_ord2utf.c",
    "pcre2_pattern_info.c",
    "pcre2_script_run.c",
    "pcre2_serialize.c",
    "pcre2_string_utils.c",
    "pcre2_study.c",
    "pcre2_substitute.c",
    "pcre2_substring.c",
    "pcre2_tables.c",
    "pcre2_ucd.c",
    "pcre2_valid_utf.c",
    "pcre2_xclass.c",
];

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let upstream = manifest.join("upstream");
    let target = std::env::var("TARGET").unwrap();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=upstream");

    let mut builder = cc::Build::new();
    builder
        .define("PCRE2_CODE_UNIT_WIDTH", "8")
        .define("HAVE_STDLIB_H", "1")
        .define("HAVE_MEMMOVE", "1")
        .define("HAVE_CONFIG_H", "1")
        .define("PCRE2_STATIC", "1")
        .define("STDC_HEADERS", "1")
        .define("SUPPORT_PCRE2_8", "1")
        .define("SUPPORT_UNICODE", "1")
        .define("SUPPORT_JIT", "1");
    if target.contains("windows") {
        builder.define("HAVE_WINDOWS_H", "1");
    }
    builder.include(upstream.join("src")).include(upstream.join("include")).warnings(false);
    for source in SOURCES {
        builder.file(upstream.join("src").join(source));
    }
    builder.compile("pcre2");
    // ugrep includes <pcre2.h> from here (`DEP_PCRE2_INCLUDE`).
    println!("cargo:include={}", upstream.join("include").display());
}
