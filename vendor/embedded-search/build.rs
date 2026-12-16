//! Compiles the search tools the 2.1.337 reference embeds in its macOS and
//! Linux builds, from the upstream releases vendored beside this file:
//!
//! - bfs 4.1.1 with oniguruma 6.9.10 (`find` runs it as `ARGV0=bfs`);
//! - ugrep 7.8.4 with its RE/flex library and 7-Zip LZMA SDK, PCRE2 10.46
//!   (from the patched `pcre2-sys`), zlib 1.3.1, bzip2 1.0.8, brotli 1.1.0
//!   and the zstd `zstd-sys` already builds (`grep` runs it as
//!   `ARGV0=ugrep`).
//!
//! The reference's Windows builds carry ugrep and ripgrep but no bfs (their
//! `find`/`grep` shadowing reads `EMBEDDED_SEARCH_TOOLS`, win32-x64
//! @311396128), so Windows builds ugrep alone; ripgrep is a Rust dependency
//! and builds everywhere.
//!
//! bfs is configured the way its own `configure` does it: each
//! `build/has/*.c` probe is compiled and linked for the target, with the
//! reference's `--enable-release --with-oniguruma` choices and the symbol
//! poisoning its CPPFLAGS carry (functions newer than the oldest libc the
//! binary supports). ugrep's `config.h` follows its `configure.ac` checks.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    println!("cargo:rerun-if-changed=build.rs");
    if os != "macos" && os != "linux" && !(os == "windows" && env == "msvc") {
        return;
    }
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for dir in ["bfs-4.1.1", "onig-6.9.10", "ugrep-7.8.4", "zlib-1.3.1", "bzip2-1.0.8", "brotli-1.1.0", "shim"] {
        println!("cargo:rerun-if-changed={}", root.join(dir).display());
    }
    let target = Target::read();
    if !target.windows() {
        build_onig(&root, &out);
        build_bfs(&root, &out, &target);
    }
    build_zlib(&root, &target);
    build_bzip2(&root, &target);
    build_brotli(&root);
    build_7z(&root);
    build_ugrep(&root, &out, &target);
}

struct Target {
    os: String,
    arch: String,
    env: String,
}

impl Target {
    fn read() -> Self {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        Target { os: var("CARGO_CFG_TARGET_OS"), arch: var("CARGO_CFG_TARGET_ARCH"), env: var("CARGO_CFG_TARGET_ENV") }
    }

    fn macos(&self) -> bool {
        self.os == "macos"
    }

    fn windows(&self) -> bool {
        self.os == "windows"
    }

    /// MSVC's compiler (cl, or clang-cl under cargo-xwin) takes `/`-style
    /// options and has no `-pthread` or GNU language modes.
    fn msvc(&self) -> bool {
        self.env == "msvc"
    }

    /// The reference's platform key (`darwin-arm64`, `linux-x64-musl`, ...).
    fn platform(&self) -> String {
        let arch = if self.arch == "aarch64" { "arm64" } else { "x64" };
        match (self.macos(), self.env == "musl") {
            (true, _) => format!("darwin-{arch}"),
            (false, true) => format!("linux-{arch}-musl"),
            (false, false) => format!("linux-{arch}"),
        }
    }
}

fn c_build() -> cc::Build {
    let mut build = cc::Build::new();
    build.warnings(false).flag_if_supported("-w");
    build
}

// ---------------------------------------------------------------------------
// oniguruma 6.9.10 (bfs `-regextype findutils-default` and the other
// non-POSIX regex types)

const ONIG_SOURCES: [&str; 43] = [
    "regparse.c", "regcomp.c", "regexec.c", "regenc.c", "regerror.c", "regext.c", "regsyntax.c", "regtrav.c",
    "regversion.c", "st.c", "reggnu.c", "unicode.c", "unicode_unfold_key.c", "unicode_fold1_key.c",
    "unicode_fold2_key.c", "unicode_fold3_key.c", "ascii.c", "utf8.c", "utf16_be.c", "utf16_le.c", "utf32_be.c",
    "utf32_le.c", "euc_jp.c", "euc_jp_prop.c", "sjis.c", "sjis_prop.c", "iso8859_1.c", "iso8859_2.c", "iso8859_3.c",
    "iso8859_4.c", "iso8859_5.c", "iso8859_6.c", "iso8859_7.c", "iso8859_8.c", "iso8859_9.c", "iso8859_10.c",
    "iso8859_11.c", "iso8859_13.c", "iso8859_14.c", "iso8859_15.c", "iso8859_16.c", "euc_tw.c", "euc_kr.c",
];
const ONIG_MORE_SOURCES: [&str; 5] = ["big5.c", "gb18030.c", "koi8_r.c", "cp1251.c", "onig_init.c"];

/// `config.h` as oniguruma's CMake build writes it for an LP64 unix target.
const ONIG_CONFIG: &str = "#define HAVE_ALLOCA 1\n#define HAVE_ALLOCA_H 1\n#define HAVE_STDINT_H 1\n#define HAVE_SYS_TIMES_H 1\n#define HAVE_SYS_TIME_H 1\n#define HAVE_SYS_TYPES_H 1\n#define HAVE_UNISTD_H 1\n#define HAVE_INTTYPES_H 1\n#define PACKAGE \"onig\"\n#define PACKAGE_VERSION \"6.9.10\"\n#define SIZEOF_INT 4\n#define SIZEOF_LONG 8\n#define SIZEOF_LONG_LONG 8\n#define SIZEOF_VOIDP 8\n#define VERSION \"6.9.10\"\n";

fn build_onig(root: &Path, out: &Path) {
    let gen = out.join("onig");
    std::fs::create_dir_all(&gen).unwrap();
    std::fs::write(gen.join("config.h"), ONIG_CONFIG).unwrap();
    let src = root.join("onig-6.9.10/src");
    let mut build = c_build();
    build.include(&gen).include(&src);
    for file in ONIG_SOURCES.iter().chain(ONIG_MORE_SOURCES.iter()) {
        build.file(src.join(file));
    }
    build.compile("claude_es_onig");
}

// ---------------------------------------------------------------------------
// bfs 4.1.1

/// `bfs -version`'s build lines (`bfs_confflags` .. `bfs_ldlibs`) as each of
/// the reference's builds prints them (darwin-x64 @147412095, linux-arm64
/// @27297719 and the matching records of the other four).
fn bfs_build_lines(platform: &str) -> [&'static str; 6] {
    const DARWIN_CONF: &str = "--enable-release --with-oniguruma --without-libselinux --without-libacl --without-liburing --without-libcap";
    const LINUX_CONF: &str = "--enable-release --with-oniguruma --without-libselinux --without-libacl";
    const DARWIN_CPP: &str = "-Isrc -Igen -include src/prelude.h -DNDEBUG -MD -MP -Wundef-prefix=BFS_ -Dfdclosedir=__bfs_poison_fdclosedir_macos_26_4 -I/tmpfs/bun/embedded/oniguruma/src";
    const LINUX_CPP: &str = "-Isrc -Igen -include src/prelude.h -DNDEBUG -MD -MP -Wundef-prefix=BFS_ -Dposix_getdents=__bfs_poison_posix_getdents_musl_1_2_5 -Dgetdents64=__bfs_poison_getdents64_glibc_2_30 -Dposix_spawn_file_actions_addfchdir_np=__bfs_poison_addfchdir_np_glibc_2_29 -I/tmpfs/bun/embedded/oniguruma/src";
    const CFLAGS: &str = "-O3 -std=c23 -pthread -Wformat=2 -Wimplicit-fallthrough -Werror=implicit -Wmissing-declarations -Wmissing-variable-declarations -Wshadow -Wsign-compare -Wstrict-prototypes -g -Wall ";
    const DARWIN_LD: &str = "-L/tmpfs/bun/build/release/deps/oniguruma";
    const LINUX_LD: &str = "-Wl,-z,now -L/tmpfs/bun/build/release/deps/oniguruma -no-pie";
    let cc = match platform {
        "darwin-arm64" => "/opt/llvm/bin/clang --target=arm64-apple-macosx -isysroot /opt/macos-sdk/MacOSX26.5.sdk -mmacosx-version-min=13.0 -mlinker-version=705 --ld-path=/opt/llvm/bin/ld64.lld",
        "darwin-x64" => "/opt/llvm/bin/clang --target=x86_64-apple-macosx -isysroot /opt/macos-sdk/MacOSX26.5.sdk -mmacosx-version-min=13.0 -mlinker-version=705 --ld-path=/opt/llvm/bin/ld64.lld",
        "linux-x64" => "/opt/llvm/bin/clang --target=x86_64-linux-gnu --sysroot=/opt/linux-sysroot-glibc",
        "linux-arm64" => "/opt/llvm/bin/clang --target=aarch64-linux-gnu --sysroot=/opt/linux-sysroot-glibc-arm64",
        "linux-x64-musl" => "/opt/llvm/bin/clang --target=x86_64-alpine-linux-musl --sysroot=/opt/linux-sysroot-musl --ld-path=/opt/llvm/bin/ld.lld",
        _ => "/opt/llvm/bin/clang --target=aarch64-alpine-linux-musl --sysroot=/opt/linux-sysroot-musl-arm64 --ld-path=/opt/llvm/bin/ld.lld",
    };
    if platform.starts_with("darwin") {
        [DARWIN_CONF, cc, DARWIN_CPP, CFLAGS, DARWIN_LD, "-lonig "]
    } else {
        [LINUX_CONF, cc, LINUX_CPP, CFLAGS, LINUX_LD, "-lonig -lrt"]
    }
}

/// The reference's symbol poisoning: interfaces newer than the oldest libc
/// (glibc 2.28, musl 1.2.x) or macOS (13.0) the binary runs on.
fn bfs_poisons(target: &Target) -> &'static [(&'static str, &'static str)] {
    if target.macos() {
        &[("fdclosedir", "__bfs_poison_fdclosedir_macos_26_4")]
    } else {
        &[
            ("posix_getdents", "__bfs_poison_posix_getdents_musl_1_2_5"),
            ("getdents64", "__bfs_poison_getdents64_glibc_2_30"),
            ("posix_spawn_file_actions_addfchdir_np", "__bfs_poison_addfchdir_np_glibc_2_29"),
        ]
    }
}

/// `build/embed.sh`: a string as a NUL-terminated C byte list.
fn embed(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes().chain(std::iter::once(0)) {
        out.push_str(&format!("0x{byte:02x}, "));
    }
    out.push('\n');
    out
}

/// The macro `build/define-if.sh` names for a probe (`has/st-flags` →
/// `BFS_HAS_ST_FLAGS`).
fn bfs_macro(slug: &str) -> String {
    format!("BFS_{}", slug.to_ascii_uppercase().replace(['/', '-'], "_"))
}

fn build_bfs(root: &Path, out: &Path, target: &Target) {
    let bfs = root.join("bfs-4.1.1");
    let src = bfs.join("src");
    let gen = out.join("bfs-gen");
    let probes = out.join("bfs-probes");
    std::fs::create_dir_all(&gen).unwrap();
    std::fs::create_dir_all(&probes).unwrap();

    let compiler = c_build().get_compiler();
    let poisons = bfs_poisons(target);
    let base_args = |extra: &[String]| -> Command {
        let mut command = compiler.to_command();
        command.arg(format!("-I{}", src.display())).arg("-include").arg(src.join("prelude.h"));
        for (name, poison) in poisons {
            command.arg(format!("-D{name}={poison}"));
        }
        command.args(extra);
        command
    };
    let compiles = |file: &Path, extra: &[String], name: &str| -> bool {
        let output = probes.join(name);
        let mut command = base_args(extra);
        command.arg("-pthread").arg("-Werror=implicit").arg(file).arg("-o").arg(&output);
        if !target.macos() {
            command.arg("-lrt");
        }
        command.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        command.status().is_ok_and(|status| status.success())
    };

    // `build/flags/std.c`: the newest C standard the compiler takes.
    let std_probe = probes.join("std.c");
    std::fs::write(&std_probe, "int main(void) { return 0; }\n").unwrap();
    let std_flag = ["-std=c23", "-std=c2x", "-std=c17"]
        .into_iter()
        .find(|flag| compiles(&std_probe, &[flag.to_string()], "std"))
        .unwrap_or("-std=c17");
    let std_args = [std_flag.to_string()];

    // `build/has/*.c`, compiled and linked for the target in parallel.
    let mut slugs: Vec<String> = std::fs::read_dir(bfs.join("build/has"))
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|name| name.strip_suffix(".c").map(str::to_string))
        .collect();
    slugs.sort();
    let results: Vec<(String, bool)> = std::thread::scope(|scope| {
        let handles: Vec<_> = slugs
            .iter()
            .map(|slug| {
                let file = bfs.join("build/has").join(format!("{slug}.c"));
                let compiles = &compiles;
                let std_args = &std_args;
                scope.spawn(move || (slug.clone(), compiles(&file, std_args, &format!("has-{slug}"))))
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().unwrap()).collect()
    });

    let mut config = String::from("// gen/config.h\n#ifndef BFS_CONFIG_H\n#define BFS_CONFIG_H\n");
    for (package, on) in [("libacl", false), ("libcap", false), ("libselinux", false), ("liburing", false), ("oniguruma", true)] {
        config.push_str(&format!("#define {} {}\n", bfs_macro(&format!("with/{package}")), on));
    }
    for (slug, on) in &results {
        config.push_str(&format!("#define {} {}\n", bfs_macro(&format!("has/{slug}")), on));
    }
    config.push_str("#endif // BFS_CONFIG_H\n");
    std::fs::write(gen.join("config.h"), config).unwrap();

    let lines = bfs_build_lines(&target.platform());
    std::fs::write(gen.join("version.i"), embed("4.1.1")).unwrap();
    for (name, text) in ["confflags.i", "cc.i", "cppflags.i", "cflags.i", "ldflags.i", "ldlibs.i"].iter().zip(lines) {
        std::fs::write(gen.join(name), embed(text)).unwrap();
    }

    let mut build = c_build();
    build
        .include(&src)
        .include(&gen)
        .include(root.join("onig-6.9.10/src"))
        .flag("-include")
        .flag(src.join("prelude.h").to_str().unwrap())
        .flag(std_flag)
        .flag("-pthread")
        .define("NDEBUG", None)
        .define("main", "claude_es_bfs_main");
    for (name, poison) in poisons {
        build.define(name, *poison);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&src)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "c"))
        .collect();
    files.sort();
    build.files(files);
    build.compile("claude_es_bfs");
    if !target.macos() {
        println!("cargo:rustc-link-lib=rt");
    }
}

// ---------------------------------------------------------------------------
// ugrep's decompressors

fn build_zlib(root: &Path, target: &Target) {
    let dir = root.join("zlib-1.3.1");
    let mut build = c_build();
    build.include(&dir).define("Z_PREFIX", None).define("_LARGEFILE64_SOURCE", "1");
    if !target.windows() {
        build.define("HAVE_UNISTD_H", None);
    }
    for file in ["adler32.c", "crc32.c", "inffast.c", "inflate.c", "inftrees.c", "zutil.c"] {
        build.file(dir.join(file));
    }
    build.compile("claude_es_zlib");
}

/// On Windows `bzlib.h` declares its API as pointers into a DLL unless
/// `BZ_EXPORT` is defined, for the library and for ugrep alike.
fn build_bzip2(root: &Path, target: &Target) {
    let dir = root.join("bzip2-1.0.8");
    let mut build = c_build();
    build.include(&dir).define("_FILE_OFFSET_BITS", "64");
    if target.windows() {
        build.define("BZ_EXPORT", None);
    }
    for file in ["blocksort.c", "bzlib.c", "compress.c", "crctable.c", "decompress.c", "huffman.c", "randtable.c"] {
        build.file(dir.join(file));
    }
    build.compile("claude_es_bz2");
}

fn build_brotli(root: &Path) {
    let dir = root.join("brotli-1.1.0/c");
    let mut build = c_build();
    build.include(dir.join("include"));
    for file in ["common/constants.c", "common/context.c", "common/dictionary.c", "common/platform.c", "common/shared_dictionary.c", "common/transform.c", "dec/bit_reader.c", "dec/decode.c", "dec/huffman.c", "dec/state.c"] {
        build.file(dir.join(file));
    }
    build.compile("claude_es_brotli");
}

/// `lzma/C/Makefile.am` (`libviiz.a`).
fn build_7z(root: &Path) {
    let dir = root.join("ugrep-7.8.4/lzma/C");
    let mut build = c_build();
    build
        .include(&dir)
        .define("Z7_PPMD_SUPPORT", None)
        .define("Z7_EXTRACT_ONLY", None)
        .define("NDEBUG", None)
        .define("_REENTRANT", None)
        .define("_FILE_OFFSET_BITS", "64")
        .define("_LARGEFILE_SOURCE", None);
    for file in [
        "viizip.c", "7zAlloc.c", "7zArcIn.c", "7zBuf.c", "7zBuf2.c", "7zCrc.c", "7zCrcOpt.c", "7zDec.c", "7zFile.c",
        "7zStream.c", "Bcj2.c", "Bra.c", "Bra86.c", "BraIA64.c", "CpuArch.c", "Delta.c", "Lzma2Dec.c", "LzmaDec.c",
        "Ppmd7.c", "Ppmd7Dec.c",
    ] {
        build.file(dir.join(file));
    }
    build.compile("claude_es_viiz");
}

// ---------------------------------------------------------------------------
// ugrep 7.8.4

/// `config.h` as `configure` finds the target: the C library, the PCRE2 and
/// decompression libraries built here, and 7-Zip. Windows builds have no
/// `configure`: `ugrep.hpp` covers the C library there, so only the
/// libraries are named.
fn ugrep_config(target: &Target) -> String {
    let libraries = ["HAVE_LIBBROTLI", "HAVE_LIBBZ2", "HAVE_LIBZ", "HAVE_LIBZSTD", "HAVE_PCRE2"];
    let mut text = String::from("/* config.h for the embedded ugrep 7.8.4 */\n");
    if target.windows() {
        for define in libraries {
            text.push_str(&format!("#define {define} 1\n"));
        }
        text.push_str("#define PACKAGE \"ugrep\"\n#define PACKAGE_VERSION \"7.8.4\"\n#define VERSION \"7.8.4\"\n");
        return text;
    }
    let mut defines = vec![
        "HAVE_7ZIP", "HAVE_CXX11", "HAVE_DIRENT_H", "HAVE_GETPAGESIZE", "HAVE_INTTYPES_H", "HAVE_LIBBROTLI",
        "HAVE_LIBBZ2", "HAVE_LIBZ", "HAVE_LIBZSTD", "HAVE_MMAP", "HAVE_PCRE2", "HAVE_PTHREAD", "HAVE_PTHREAD_PRIO_INHERIT",
        "HAVE_SCHED_H", "HAVE_STATFS", "HAVE_STATVFS", "HAVE_STDINT_H", "HAVE_STDIO_H", "HAVE_STDLIB_H", "HAVE_STRINGS_H",
        "HAVE_STRING_H", "HAVE_STRNCASECMP", "HAVE_STRUCT_DIRENT_D_INO", "HAVE_STRUCT_DIRENT_D_TYPE", "HAVE_SYS_MOUNT_H",
        "HAVE_SYS_PARAM_H", "HAVE_SYS_RESOURCE_H", "HAVE_SYS_STATVFS_H", "HAVE_SYS_STAT_H", "HAVE_SYS_TIME_H",
        "HAVE_SYS_TYPES_H", "HAVE_UNISTD_H", "STDC_HEADERS",
    ];
    if target.macos() {
        defines.extend([
            "HAVE_F_RDAHEAD", "HAVE_PTHREAD_SET_QOS_CLASS_SELF_NP", "HAVE_STRUCT_STAT_ST_ATIMESPEC",
            "HAVE_STRUCT_STAT_ST_CTIMESPEC", "HAVE_STRUCT_STAT_ST_MTIMESPEC",
        ]);
    } else {
        defines.extend([
            "HAVE_O_NOATIME", "HAVE_SCHED_SETAFFINITY", "HAVE_STRUCT_STAT_ST_ATIM", "HAVE_STRUCT_STAT_ST_CTIM",
            "HAVE_STRUCT_STAT_ST_MTIM",
        ]);
    }
    for define in defines {
        text.push_str(&format!("#define {define} 1\n"));
    }
    text.push_str("#define PACKAGE \"ugrep\"\n#define PACKAGE_VERSION \"7.8.4\"\n#define VERSION \"7.8.4\"\n");
    text
}

/// `PLATFORM` (`configure`'s `$host`) as the reference's builds print it in
/// `ugrep --version`.
fn ugrep_platform(target: &Target) -> &'static str {
    match target.platform().as_str() {
        "darwin-arm64" => "aarch64-apple-macosx",
        "darwin-x64" => "x86_64-apple-macosx",
        "linux-x64" => "x86_64-pc-linux-gnu",
        "linux-arm64" => "aarch64-unknown-linux-gnu",
        "linux-x64-musl" => "x86_64-alpine-linux-musl",
        _ => "aarch64-alpine-linux-musl",
    }
}

fn build_ugrep(root: &Path, out: &Path, target: &Target) {
    let ugrep = root.join("ugrep-7.8.4");
    let gen = out.join("ugrep-gen");
    std::fs::create_dir_all(&gen).unwrap();
    std::fs::write(gen.join("config.h"), ugrep_config(target)).unwrap();
    let pcre2 = PathBuf::from(std::env::var_os("DEP_PCRE2_INCLUDE").expect("pcre2-sys hands over its include folder"));
    let zstd_includes: Vec<PathBuf> = match std::env::var("DEP_ZSTD_INCLUDE") {
        Ok(paths) if !paths.is_empty() => paths.split(';').filter(|p| !p.is_empty()).map(PathBuf::from).collect(),
        _ => vec![PathBuf::from(std::env::var_os("DEP_ZSTD_ROOT").expect("zstd-sys hands over its include/root folder")).join("include")],
    };
    let simd: &[(&str, Option<&str>)] = if target.arch == "x86_64" { &[("HAVE_SSE2", None)] } else { &[("HAVE_NEON", None)] };

    let cxx = |build: &mut cc::Build| {
        build
            .cpp(true)
            .include(ugrep.join("include"))
            .include(&gen)
            .include(&pcre2)
            .define("HAVE_CONFIG_H", None)
            .define("WITH_NO_INDENT", None)
            .define("PCRE2_STATIC", None);
        // MSVC compiles C++14 by default and always has SSE2 on x64.
        if !target.msvc() {
            build.std("gnu++11");
            if target.arch == "x86_64" {
                build.flag("-msse2");
            }
        }
        for (name, value) in simd {
            build.define(name, *value);
        }
    };

    // RE/flex (`lib/Makefile.am`).
    let mut reflex = c_build();
    cxx(&mut reflex);
    reflex.define("WITH_NO_CODEGEN", None);
    for file in [
        "convert.cpp", "debug.cpp", "error.cpp", "input.cpp", "matcher.cpp", "matcher_avx2.cpp", "matcher_avx512bw.cpp",
        "pattern.cpp", "posix.cpp", "simd.cpp", "simd_avx2.cpp", "simd_avx512bw.cpp", "unicode.cpp", "utf8.cpp",
        "block_scripts.cpp", "language_scripts.cpp", "letter_scripts.cpp", "letter_case.cpp", "composer.cpp",
    ] {
        reflex.file(ugrep.join("lib").join(file));
    }
    reflex.compile("claude_es_reflex");

    // ugrep itself (`src/Makefile.am`); `main` becomes `ugrep_main` (on
    // Windows `wmain`, which takes UTF-16 arguments, becomes
    // `ugrep_wmain`), which the shim hands to Rust under C linkage.
    // Windows keeps ugrep.hpp's `PLATFORM` (`WIN64`, as the reference's
    // win32 builds print it) and has no installed patterns folder.
    let mut app = c_build();
    cxx(&mut app);
    app.include(ugrep.join("src"))
        .include(ugrep.join("lzma/C"))
        .include(root.join("zlib-1.3.1"))
        .include(root.join("bzip2-1.0.8"))
        .include(root.join("brotli-1.1.0/c/include"))
        .includes(&zstd_includes)
        .define("Z_PREFIX", None)
        .define("WITH_COLOR", None);
    if target.windows() {
        app.define("BZ_EXPORT", None).define("wmain", "ugrep_wmain");
    } else {
        app.define("PLATFORM", format!("\"{}\"", ugrep_platform(target)).as_str())
            .define("GREP_PATH", "\"/usr/local/share/ugrep/patterns\"")
            .define("main", "ugrep_main")
            .flag("-pthread");
    }
    for file in ["ugrep.cpp", "cnf.cpp", "glob.cpp", "output.cpp", "query.cpp", "screen.cpp", "stats.cpp", "vkey.cpp"] {
        app.file(ugrep.join("src").join(file));
    }
    app.file(root.join("shim/ugrep_main.cpp"));
    app.compile("claude_es_ugrep");
    // ugrep checks config file ownership with the process token
    // (`OpenProcessToken`, `GetSecurityInfo`: advapi32) and names the host
    // for `--hyperlink` (`gethostname`: ws2_32, which its own
    // `#pragma comment` asks for only under MSVC's linker).
    if target.windows() {
        for lib in ["advapi32", "ws2_32"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }

    // `zopen.c` is C.
    let mut zopen = c_build();
    zopen
        .include(ugrep.join("src"))
        .include(&gen)
        .define("HAVE_CONFIG_H", None)
        .define("_FILE_OFFSET_BITS", "64")
        .file(ugrep.join("src/zopen.c"));
    zopen.compile("claude_es_zopen");
}
