const CLASSES: [&str; 5] = ["runs_tests", "builds", "lints", "installs_packages", "serves_or_watches"];
const SERVES: &str = "serves_or_watches";

type Verbs = &'static [(&'static str, &'static [&'static str])];

#[derive(Clone, Copy, Default)]
struct Tool {
    verbs: Verbs,
    script_after: &'static [&'static str],
    command_after: &'static [&'static str],
    verb_may_be_script: bool,
    value_flags: &'static [&'static str],
    runs_the_rest: bool,
    own_verbs: &'static [&'static str],
    bare: Option<&'static str>,
    anywhere: Verbs,
}

const NONE: Tool = Tool {
    verbs: &[],
    script_after: &[],
    command_after: &[],
    verb_may_be_script: false,
    value_flags: &[],
    runs_the_rest: false,
    own_verbs: &[],
    bare: None,
    anywhere: &[],
};

const PACKAGE_RUNNER: Tool = Tool {
    verbs: &[
        ("installs_packages", &["install", "i", "ci", "add", "update", "upgrade", "up", "remove", "rm", "uninstall", "link", "rebuild", "dedupe", "prune"]),
        ("runs_tests", &["t"]),
    ],
    script_after: &["run", "run-script"],
    command_after: &["exec", "dlx", "x"],
    verb_may_be_script: true,
    value_flags: &["--prefix", "-w", "--workspace", "workspace", "-C", "--cwd", "--dir", "--filter", "-F"],
    ..NONE
};
const FRAMEWORK: Tool = Tool { script_after: &["run"], verb_may_be_script: true, ..NONE };
const PY_ENV: Tool = Tool {
    verbs: &[
        ("installs_packages", &["install", "add", "update", "upgrade", "lock", "sync", "remove", "uninstall", "create", "env", "venv", "pip", "tool", "python", "inject"]),
        ("builds", &["build"]),
    ],
    command_after: &["run"],
    value_flags: &["-n", "--name", "-p", "--prefix", "--cwd", "--directory", "--project", "--python", "--with", "--with-requirements", "--extra", "--group", "--env-file"],
    ..NONE
};
const JVM_BUILD: Tool = Tool {
    anywhere: &[
        ("runs_tests", &["test", "verify", "check", "integration-test"]),
        ("builds", &["compile", "package", "install", "build", "assemble", "jar", "bootJar"]),
    ],
    value_flags: &["-x", "--exclude-task"],
    ..NONE
};
const OS_PACKAGES: Tool = Tool {
    verbs: &[("installs_packages", &["install", "reinstall", "add", "update", "upgrade", "dist-upgrade", "full-upgrade", "remove", "purge", "autoremove"])],
    ..NONE
};
const TYPESCRIPT: Tool = Tool { anywhere: &[("lints", &["--noEmit"]), (SERVES, &["-w"])], ..NONE };
const BAZEL: Tool = Tool { verbs: &[("runs_tests", &["test", "coverage"]), ("builds", &["build"])], ..NONE };
const NYC_FLAGS: [&str; 19] = [
    "-r", "--reporter", "-x", "--exclude", "-n", "--include", "--branches", "--functions", "--lines", "--statements", "-e", "--extension", "-t",
    "--temp-dir", "--cwd", "--nycrc-path", "--report-dir", "-i", "--require",
];
const C8_FLAGS: [&str; 16] = [
    "-r", "--reporter", "-x", "--exclude", "-n", "--include", "--branches", "--functions", "--lines", "--statements", "-o", "--reports-dir",
    "--temp-directory", "-c", "--config", "--src",
];

fn tool(program: &str) -> Tool {
    match program {
        "npm" | "pnpm" | "bun" => PACKAGE_RUNNER,
        "yarn" => Tool { bare: Some("installs_packages"), ..PACKAGE_RUNNER },
        "npx" => Tool { runs_the_rest: true, value_flags: &["-p", "--package", "-c", "--call"], ..NONE },
        "bunx" => Tool { runs_the_rest: true, ..NONE },
        "nx" | "turbo" | "vite" | "next" | "ng" | "nuxt" | "astro" | "remix" | "gatsby" | "expo" | "svelte-kit" | "react-scripts" | "vue-cli-service"
        | "storybook" | "mkdocs" | "hugo" | "rspack" | "rsbuild" => FRAMEWORK,
        "nyc" => Tool { runs_the_rest: true, own_verbs: &["report", "check-coverage", "instrument", "merge"], value_flags: &NYC_FLAGS, ..NONE },
        "c8" => Tool { runs_the_rest: true, own_verbs: &["report", "check-coverage"], value_flags: &C8_FLAGS, ..NONE },
        "node" => Tool { anywhere: &[("runs_tests", &["--test"])], ..NONE },
        "tsx" => Tool { verbs: &[(SERVES, &["watch"])], ..NONE },
        "deno" => Tool {
            verbs: &[
                ("runs_tests", &["test", "bench"]),
                ("lints", &["lint", "fmt", "check"]),
                ("installs_packages", &["install", "add", "cache"]),
                ("builds", &["compile", "bundle"]),
                (SERVES, &["serve"]),
            ],
            script_after: &["task"],
            ..NONE
        },
        "tsc" | "tsgo" => TYPESCRIPT,
        "webpack" => Tool { verbs: &[(SERVES, &["serve", "watch"])], anywhere: &[(SERVES, &["-w"])], ..NONE },
        "playwright" => Tool { verbs: &[("runs_tests", &["test"]), ("installs_packages", &["install", "install-deps"])], ..NONE },
        "pip" => Tool { verbs: &[("installs_packages", &["install", "uninstall", "download", "wheel"])], ..NONE },
        "uv" | "poetry" | "pipenv" | "pdm" | "hatch" | "pipx" | "conda" | "mamba" | "micromamba" => PY_ENV,
        "uvx" => Tool { runs_the_rest: true, value_flags: &["--from", "--with", "--python", "-p"], ..NONE },
        "jupyter" => Tool { verbs: &[(SERVES, &["notebook", "lab", "server"])], ..NONE },
        "flask" => Tool { verbs: &[(SERVES, &["run"])], ..NONE },
        "fastapi" => Tool { verbs: &[(SERVES, &["dev", "run"])], ..NONE },
        "django-admin" => Tool { verbs: &[("runs_tests", &["test"]), (SERVES, &["runserver"])], ..NONE },
        "cargo" => Tool {
            verbs: &[
                ("runs_tests", &["test", "nextest", "bench"]),
                ("builds", &["build", "doc", "rustc"]),
                ("lints", &["check", "clippy", "fmt"]),
                ("installs_packages", &["install", "add", "update", "fetch"]),
                (SERVES, &["watch"]),
            ],
            value_flags: &["--manifest-path", "--config", "-Z"],
            ..NONE
        },
        "go" => Tool {
            verbs: &[("runs_tests", &["test"]), ("builds", &["build", "generate"]), ("lints", &["vet", "fmt"]), ("installs_packages", &["get", "install", "mod"])],
            value_flags: &["-C"],
            ..NONE
        },
        "dotnet" => Tool {
            verbs: &[("runs_tests", &["test"]), ("builds", &["build", "publish", "pack"]), ("lints", &["format"]), ("installs_packages", &["restore", "add"])],
            ..NONE
        },
        "bazel" | "bazelisk" => BAZEL,
        "make" => Tool {
            bare: Some("builds"),
            verbs: &[("builds", &["all", "install"]), ("runs_tests", &["check"])],
            verb_may_be_script: true,
            value_flags: &["-C", "-f", "-j"],
            ..NONE
        },
        "just" => Tool { verb_may_be_script: true, value_flags: &["-f", "--justfile", "-d", "--working-directory"], ..NONE },
        "task" => Tool { verb_may_be_script: true, value_flags: &["-t", "--taskfile", "-d", "--dir"], ..NONE },
        "mvn" | "mvnw" | "gradle" | "gradlew" | "sbt" => JVM_BUILD,
        "swift" => Tool { verbs: &[("runs_tests", &["test"]), ("builds", &["build"])], ..NONE },
        "zig" => Tool {
            verbs: &[("runs_tests", &["test"]), ("lints", &["fmt"]), ("builds", &["build-exe", "build-lib", "build-obj", "cc", "c++"])],
            script_after: &["build"],
            anywhere: &[("builds", &["build"])],
            ..NONE
        },
        "dart" => Tool {
            verbs: &[("runs_tests", &["test"]), ("builds", &["compile"]), ("lints", &["analyze", "format", "fix"]), ("installs_packages", &["pub"])],
            ..NONE
        },
        "flutter" => Tool {
            verbs: &[
                ("runs_tests", &["test", "drive"]),
                ("builds", &["build"]),
                ("lints", &["analyze"]),
                ("installs_packages", &["pub", "upgrade", "precache"]),
                (SERVES, &["run"]),
            ],
            ..NONE
        },
        "conan" => Tool { verbs: &[("runs_tests", &["test"]), ("builds", &["build", "create"]), ("installs_packages", &["install", "download"])], ..NONE },
        "buf" => Tool { verbs: &[("builds", &["build", "generate"]), ("lints", &["lint", "format", "breaking"])], ..NONE },
        "wasm-pack" => Tool { verbs: &[("runs_tests", &["test"]), ("builds", &["build", "pack"])], ..NONE },
        "valgrind" => Tool { runs_the_rest: true, ..NONE },
        "apt" | "apt-get" | "apk" | "brew" | "dnf" | "yum" | "snap" => OS_PACKAGES,
        "gem" => Tool { verbs: &[("installs_packages", &["install", "update"])], ..NONE },
        "composer" => Tool { verbs: &[("installs_packages", &["install", "update", "require"])], ..NONE },
        "bundle" => Tool { verbs: &[("installs_packages", &["install", "update", "add"])], command_after: &["exec"], ..NONE },
        "rake" => Tool { verbs: &[("runs_tests", &["spec"])], verb_may_be_script: true, ..NONE },
        "rails" => Tool { verbs: &[("runs_tests", &["test", "t"]), (SERVES, &["server", "s"])], ..NONE },
        "mix" => Tool {
            verbs: &[
                ("runs_tests", &["test"]),
                ("builds", &["compile", "release"]),
                ("lints", &["format", "credo", "dialyzer"]),
                ("installs_packages", &["deps.get", "deps.update", "local.hex", "local.rebar"]),
                (SERVES, &["phx.server"]),
            ],
            ..NONE
        },
        _ => NONE,
    }
}

fn category(program: &str) -> Option<&'static str> {
    const TABLE: &[(&str, &[&str])] = &[
        (
            "python",
            &[
                "python", "ipython", "pip", "pipx", "uv", "uvx", "poetry", "pipenv", "pdm", "hatch", "conda", "mamba", "micromamba", "virtualenv", "pytest",
                "py.test", "tox", "nox", "coverage", "ruff", "mypy", "pyright", "black", "flake8", "pylint", "isort", "pre-commit", "jupyter", "uvicorn",
                "gunicorn", "streamlit", "flask", "pyinstaller", "ty", "basedpyright", "dmypy", "behave", "django-admin", "fastapi", "maturin",
            ],
        ),
        (
            "node",
            &[
                "node", "bun", "deno", "tsx", "ts-node", "npm", "npx", "bunx", "yarn", "pnpm", "corepack", "tsc", "jest", "vitest", "mocha", "cypress",
                "eslint", "prettier", "biome", "stylelint", "vite", "webpack", "esbuild", "rollup", "parcel", "swc", "babel", "tsup", "tailwindcss", "next",
                "ng", "nuxt", "astro", "remix", "gatsby", "expo", "svelte-kit", "react-scripts", "vue-cli-service", "storybook", "nx", "turbo", "nodemon",
                "pm2", "http-server", "serve", "tsgo", "vue-tsc", "svelte-check", "oxlint", "knip", "ava", "jasmine", "karma", "tap", "nyc", "c8", "rspack",
                "rsbuild", "tsdown",
            ],
        ),
        ("shell_script", &["bash", "sh", "zsh", "dash", "ksh", "fish", "pwsh", "shellcheck"]),
        (
            "other_runtime",
            &[
                "ruby", "perl", "php", "Rscript", "R", "julia", "gem", "bundle", "rake", "rails", "rspec", "rubocop", "composer", "phpunit", "pest",
                "phpstan", "php-cs-fixer", "elixir", "mix",
            ],
        ),
        (
            "compiled_lang",
            &[
                "gcc", "g++", "cc", "c++", "clang", "clang++", "ld", "make", "cmake", "ctest", "ninja", "meson", "bazel", "clang-format", "clang-tidy",
                "rustc", "cargo", "rustup", "rustfmt", "go", "gofmt", "golangci-lint", "java", "javac", "kotlin", "kotlinc", "scala", "scalac", "sbt", "mvn",
                "mvnw", "gradle", "gradlew", "swift", "swiftc", "xcodebuild", "dotnet", "msbuild", "nuget", "configure", "just", "task", "conan", "bazelisk",
                "zig", "dart", "flutter", "protoc", "buf", "wasm-pack", "valgrind", "cppcheck", "gotestsum", "ginkgo", "staticcheck", "ktlint", "swiftlint",
            ],
        ),
        ("os_packages", &["apt", "apt-get", "apt-cache", "dpkg", "apk", "brew", "dnf", "yum", "pacman", "snap", "rpm", "nix", "nix-shell", "nix-build", "nix-env"]),
        (
            "browser",
            &[
                "chromium", "chromium-browser", "chrome", "google-chrome", "google-chrome-stable", "chrome-headless-shell", "headless_shell", "msedge",
                "firefox", "chromedriver", "geckodriver", "playwright", "puppeteer", "lighthouse", "mmdc",
            ],
        ),
        ("office", &["soffice", "soffice.bin", "libreoffice", "lowriter", "localc", "loimpress", "unoconv", "unoconvert", "unoserver"]),
        (
            "typeset",
            &[
                "pandoc", "quarto", "markitdown", "extract-text", "latex", "pdflatex", "xelatex", "lualatex", "latexmk", "tectonic", "bibtex", "biber",
                "typst", "weasyprint", "asciidoctor", "mkdocs", "sphinx-build", "hugo",
            ],
        ),
        (
            "pdf",
            &[
                "pdftotext", "pdftoppm", "pdftocairo", "pdftohtml", "pdfimages", "pdfinfo", "pdffonts", "pdfunite", "pdfseparate", "pdfdetach", "pdftk",
                "pdfgrep", "pdfcrop", "pdf2ps", "ps2pdf", "qpdf", "mutool", "gs", "img2pdf", "wkhtmltopdf",
            ],
        ),
        ("ocr", &["tesseract", "ocrmypdf"]),
        (
            "image",
            &[
                "convert", "magick", "identify", "mogrify", "composite", "montage", "gm", "vips", "vipsthumbnail", "exiftool", "cwebp", "dwebp", "optipng",
                "pngquant", "jpegoptim", "gifsicle", "inkscape", "rsvg-convert", "dot", "wkhtmltoimage",
            ],
        ),
        ("audio_video", &["ffmpeg", "ffprobe", "ffplay", "avconv", "sox", "lame", "flac", "mediainfo", "mkvmerge", "MP4Box", "yt-dlp", "whisper"]),
        (
            "archive",
            &[
                "tar", "zip", "unzip", "zipinfo", "gzip", "gunzip", "zcat", "pigz", "bzip2", "bunzip2", "xz", "unxz", "zstd", "unzstd", "lz4", "brotli", "7z",
                "7za", "7zr", "unrar", "unar", "cpio",
            ],
        ),
        ("wait", &["sleep", "wait"]),
        (
            "shell_word",
            &[":", "command", "builtin", "pushd", "popd", "shopt", "let", "shift", "return", "break", "continue", "umask", "hash", "jobs", "fg", "bg", "disown"],
        ),
    ];
    // `new Map(...)` keeps the last category a name is listed under.
    TABLE.iter().rev().find(|(_, names)| names.contains(&program)).map(|(class, _)| *class)
}

fn default_class(program: &str) -> Option<&'static str> {
    const TABLE: &[(&str, &[&str])] = &[
        (
            "runs_tests",
            &[
                "pytest", "py.test", "tox", "nox", "coverage", "jest", "vitest", "mocha", "cypress", "ctest", "rspec", "phpunit", "ava", "jasmine", "karma",
                "tap", "nyc", "c8", "behave", "pest", "gotestsum", "ginkgo",
            ],
        ),
        (
            "builds",
            &[
                "gcc", "g++", "cc", "c++", "clang", "clang++", "ld", "cmake", "ninja", "meson", "rustc", "javac", "kotlinc", "scalac", "swiftc", "xcodebuild",
                "msbuild", "tsc", "webpack", "esbuild", "rollup", "parcel", "swc", "babel", "tsup", "tailwindcss", "pyinstaller", "sphinx-build", "tsgo",
                "rspack", "tsdown", "maturin", "configure", "protoc",
            ],
        ),
        (
            "lints",
            &[
                "ruff", "mypy", "pyright", "black", "flake8", "pylint", "isort", "pre-commit", "eslint", "prettier", "biome", "stylelint", "clang-format",
                "clang-tidy", "rustfmt", "gofmt", "golangci-lint", "rubocop", "shellcheck", "ty", "basedpyright", "dmypy", "vue-tsc", "svelte-check",
                "oxlint", "knip", "phpstan", "php-cs-fixer", "cppcheck", "staticcheck", "ktlint", "swiftlint",
            ],
        ),
        ("installs_packages", &["virtualenv", "rustup", "corepack"]),
        (SERVES, &["vite", "nodemon", "pm2", "http-server", "serve", "uvicorn", "gunicorn", "streamlit"]),
    ];
    TABLE.iter().rev().find(|(_, names)| names.contains(&program)).map(|(class, _)| *class)
}

const SCRIPTS: Verbs = &[
    ("runs_tests", &["test", "tests", "e2e"]),
    ("builds", &["build", "compile", "bundle"]),
    ("lints", &["lint", "typecheck", "type-check", "format", "check"]),
    (SERVES, &["dev", "develop", "start", "serve", "server", "watch", "preview", "storybook"]),
];
const WATCH_FLAGS: [&str; 3] = ["--watch", "--watchAll", "--reload"];
const ABOUT_FLAGS: [&str; 7] = ["--version", "--help", "-v", "-V", "-h", "-n", "-q"];
const PYTHON_MODULES: [(&str, &str); 8] = [
    ("unittest", "runs_tests"),
    ("doctest", "runs_tests"),
    ("venv", "installs_packages"),
    ("ensurepip", "installs_packages"),
    ("http.server", SERVES),
    ("build", "builds"),
    ("compileall", "builds"),
    ("py_compile", "builds"),
];
const PYTHON_PROGRAMS: [&str; 4] = ["markitdown", "weasyprint", "ocrmypdf", "whisper"];
const SCOPED: [(&str, &str); 5] = [
    ("@playwright/test", "playwright"),
    ("@puppeteer/browsers", "puppeteer"),
    ("@mermaid-js/mermaid-cli", "mmdc"),
    ("@angular/cli", "ng"),
    ("@biomejs/biome", "biome"),
];
const SHELLS: [&str; 5] = ["bash", "sh", "zsh", "dash", "ksh"];
const FIND_EXEC: [&str; 4] = ["-exec", "-execdir", "-ok", "-okdir"];
const MAX_DEPTH: usize = 6;
const MAX_SCRIPT_DEPTH: usize = 2;
const SCRIPT_CHARS: isize = 2000;
const MAX_WRAPPERS: usize = 4;

fn wrapper_flags(program: &str) -> Option<&'static [&'static str]> {
    Some(match program {
        "sudo" => &["-u", "-g", "-U", "-p", "-C", "-D", "-h", "-r", "-t"],
        "doas" => &["-u", "-C"],
        "env" => &["-u", "-C", "-S", "-a", "--unset", "--chdir", "--argv0"],
        "time" => &["-f", "-o", "--format", "--output"],
        "nice" => &["-n", "--adjustment"],
        "timeout" => &["-k", "-s", "--kill-after", "--signal"],
        "nohup" | "command" | "builtin" | "noglob" | "coproc" | "setsid" | "unbuffer" => &[],
        "xargs" => &["-n", "-I", "-P", "-d", "-L", "-s", "-a", "-E", "--max-args", "--max-procs", "--delimiter", "--arg-file", "--replace", "-J", "-R", "-S"],
        "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
        "caffeinate" => &["-w", "-t"],
        "exec" => &["-a"],
        "ionice" => &["-c", "-n", "--class", "--classdata"],
        "taskset" => &["-c", "--cpu-list"],
        "strace" => &["-o", "-e", "-p", "-s"],
        "parallel" => &["-j", "--jobs"],
        "xvfb-run" => &["-n", "-s", "-e", "-f", "-p", "-w", "--server-num", "--server-args", "--error-file", "--auth-file", "--wait"],
        _ => return None,
    })
}

fn assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else { return false };
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn assignment_word(word: &str) -> bool {
    assignment(word) || word.split_once("+=").is_some_and(|(name, _)| assignment(&format!("{name}=")))
}

fn expands(word: &str) -> bool {
    word.starts_with('=') || word.contains(['$', '\\', '`', '\'', '"', '*', '?', '[', '{'])
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn canonical(word: &str) -> String {
    let base = basename(word);
    let aliased = match base {
        "python3" | "python2" => "python",
        "pip3" => "pip",
        "nodejs" => "node",
        "gmake" => "make",
        "gsed" => "sed",
        "ggrep" => "grep",
        "." => "source",
        _ => base,
    };
    let versioned = |prefix: &str| aliased.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.'));
    if versioned("python") {
        "python".into()
    } else if versioned("pip") {
        "pip".into()
    } else {
        aliased.into()
    }
}

fn program(word: &str) -> String {
    let from = word.rfind('/').map_or(1, |slash| slash + 2);
    let name = match word.get(from..).and_then(|rest| rest.find('@')) {
        Some(at) => &word[..from + at],
        None => word,
    };
    if !name.starts_with('@') {
        return canonical(name);
    }
    SCOPED.iter().find(|(scoped, _)| *scoped == name).map_or_else(String::new, |(_, program)| (*program).into())
}

fn takes_value(word: &str, flags: &[&str]) -> bool {
    if flags.contains(&word) {
        return true;
    }
    if word.contains('=') {
        return false;
    }
    if word.len() > 1 && word.starts_with('-') && !word.starts_with("--") {
        let cluster: Vec<char> = word[1..].chars().collect();
        return cluster.iter().position(|c| flags.contains(&format!("-{c}").as_str())).is_some_and(|at| at == cluster.len() - 1);
    }
    word.len() > 2 && word.starts_with("--") && flags.iter().any(|flag| flag.starts_with("--") && flag.starts_with(word))
}

fn unwrap(words: &[String]) -> &[String] {
    let mut rest = words;
    for _ in 0..MAX_WRAPPERS {
        let Some(first) = rest.first() else { break };
        let name = basename(first);
        let Some(flags) = wrapper_flags(name) else { break };
        if rest.len() < 2 {
            break;
        }
        let mut at = 1;
        let mut operand_seen = name != "timeout";
        let mut ended = false;
        while at < rest.len() {
            let word = &rest[at];
            if word == "--" {
                at += 1;
                ended = true;
                break;
            }
            if takes_value(word, flags) {
                at += 2;
            } else if word.starts_with('-') || assignment(word) || assignment_word(word) {
                at += 1;
            } else if !operand_seen && !expands(word) {
                operand_seen = true;
                at += 1;
            } else if name == "nice" && nice_amount(word) {
                at += 1;
            } else {
                break;
            }
        }
        while name == "env" && ended && rest.get(at).is_some_and(|word| assignment(word) || assignment_word(word)) {
            at += 1;
        }
        if !operand_seen && ended && rest.get(at).is_some_and(|word| !expands(word)) {
            at += 1;
        }
        if at >= rest.len() {
            break;
        }
        rest = &rest[at..];
    }
    rest
}

fn nice_amount(word: &str) -> bool {
    let digits = word.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(word);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
}

fn positional<'a>(words: &'a [String], from: usize, value_flags: &[&str]) -> (Option<&'a str>, usize) {
    let mut at = from;
    while at < words.len() {
        let word = &words[at];
        if value_flags.contains(&word.as_str()) {
            at += 2;
        } else if word.starts_with('-') {
            at += 1;
        } else {
            return (Some(word), at);
        }
    }
    (None, at)
}

fn operand<'a>(words: &'a [String], from: usize, value_flags: &[&str]) -> (Option<&'a str>, usize) {
    let mut found = positional(words, from, value_flags);
    while found.0.is_some_and(assignment) {
        found = positional(words, found.1 + 1, value_flags);
    }
    found
}

fn first_class(table: Verbs, matches: impl Fn(&str) -> bool) -> Option<&'static str> {
    CLASSES.into_iter().find(|class| table.iter().any(|(named, words)| named == class && words.iter().any(|word| matches(word))))
}

fn script_class(name: Option<&str>) -> Option<&'static str> {
    let name = name?;
    first_class(SCRIPTS, |prefix| name.starts_with(prefix) && (name.len() == prefix.len() || name[prefix.len()..].starts_with([':', '-', '_'])))
}

struct Reader {
    serves: bool,
    gave_up: bool,
    script_depth: usize,
    script_chars: isize,
}

impl Reader {
    fn read_line(&mut self, line: &str) {
        for command in crate::tui::fold::simple_commands(line) {
            let Some(words) = shlex::split(&command) else {
                self.gave_up = true;
                return;
            };
            let words: Vec<String> = words.into_iter().skip_while(|word| assignment(word)).collect();
            self.walk(&words, 0, None);
        }
    }

    fn read_script(&mut self, text: &str) {
        self.script_chars -= text.chars().count() as isize;
        if self.script_depth >= MAX_SCRIPT_DEPTH || self.script_chars < 0 {
            self.gave_up = true;
            return;
        }
        self.script_depth += 1;
        self.read_line(text);
        self.script_depth -= 1;
    }

    fn walk(&mut self, words: &[String], depth: usize, expected: Option<&str>) {
        if depth > MAX_DEPTH {
            self.gave_up = true;
        }
        if self.gave_up {
            return;
        }
        if words.first().is_some_and(|word| word == "command") && words.get(1).is_some_and(|word| word == "-v" || word == "-V") {
            return;
        }
        let rest = unwrap(words);
        let Some(first) = rest.first() else { return };
        let name = program(first);
        let class = category(&name);
        if expected.is_some_and(|expected| class != Some(expected) && class != Some("browser")) {
            return;
        }
        if SHELLS.contains(&name.as_str()) {
            let mut at = 1;
            while at < rest.len() {
                let word = &rest[at];
                if word.len() > 1 && word.starts_with('-') && word[1..].chars().all(|c| c.is_ascii_alphabetic()) && word.contains('c') {
                    let script = if rest.get(at + 1).is_some_and(|next| next == "--") { rest.get(at + 2) } else { rest.get(at + 1) };
                    if let Some(script) = script.cloned() {
                        self.read_script(&script);
                    }
                    return;
                }
                let option_value = (word.starts_with(['-', '+']) && word.ends_with(['o', 'O']) && word[1..word.len() - 1].chars().all(|c| c.is_ascii_alphabetic()))
                    || word == "--rcfile"
                    || word == "--init-file";
                if option_value {
                    at += 1;
                } else if !word.starts_with('-') {
                    break;
                }
                at += 1;
            }
            return;
        }
        if name == "eval" {
            let text = rest[1..].join(" ");
            let text = text.trim();
            if !text.is_empty() {
                self.read_script(text);
                return;
            }
        }
        if name == "find" {
            let mut at = 1;
            while at < rest.len() {
                if FIND_EXEC.contains(&rest[at].as_str()) {
                    let mut end = at + 1;
                    while end < rest.len() && rest[end] != ";" && rest[end] != "+" {
                        end += 1;
                    }
                    self.walk(&rest[at + 1..end], depth + 1, None);
                    at = end;
                }
                at += 1;
            }
        }
        if class.is_none() {
            return;
        }
        if name == "python" {
            self.python(rest, depth);
        } else if name == "coverage" && rest.get(1).is_some_and(|word| word == "run") {
            self.python(&rest[1..], depth);
        }
        let tool = tool(&name);
        let flags = tool.value_flags;
        let (verb, verb_at) = operand(rest, 1, flags);
        let (next, next_at) = operand(rest, verb_at + 1, flags);
        if verb.is_some_and(|verb| tool.own_verbs.contains(&verb)) {
            return;
        }
        let mut found = verb.and_then(|verb| first_class(tool.verbs, |word| word == verb));
        if tool.runs_the_rest {
            self.walk(&rest[verb_at.min(rest.len())..], depth + 1, None);
        } else if verb.is_none() {
            if !ABOUT_FLAGS.iter().any(|flag| rest[1..].iter().any(|word| word == flag)) {
                found = tool.bare;
            }
        } else if verb.is_some_and(|verb| tool.script_after.contains(&verb)) {
            found = script_class(next);
        } else if verb.is_some_and(|verb| tool.command_after.contains(&verb)) {
            found = script_class(next);
            if found.is_none() {
                self.walk(&rest[next_at.min(rest.len())..], depth + 1, None);
                return;
            }
        } else if found.is_none() && tool.verb_may_be_script {
            found = script_class(verb);
            if found.is_none() {
                self.walk(&rest[verb_at..], depth + 1, class);
            }
        }
        if found.is_none() {
            found = first_class(tool.anywhere, |flag| {
                rest.iter().enumerate().skip(1).any(|(at, word)| word == flag && !flags.contains(&rest[at - 1].as_str()))
            })
            .or_else(|| default_class(&name));
        }
        if found == Some(SERVES) || WATCH_FLAGS.iter().any(|flag| rest[1..].iter().any(|word| word == flag)) {
            self.serves = true;
        }
    }

    fn python(&mut self, words: &[String], depth: usize) {
        let mut at = 1;
        while at < words.len() && words[at] != "-" {
            let word = &words[at];
            if !word.starts_with('-') || word.starts_with("--version") || word.starts_with("--help") {
                return;
            }
            let (flag, value) = if word.starts_with("--") {
                (None, word.as_str())
            } else {
                match word.find(['V', 'h', '?', 'c', 'm', 'W', 'X']) {
                    Some(found) => (word[found..].chars().next(), &word[found + 1..]),
                    None => (None, word.as_str()),
                }
            };
            match flag {
                Some('V' | 'h' | '?') => return,
                Some('c') => break,
                Some('m') => {
                    let module: Vec<String> = if value.is_empty() {
                        words[at + 1..].to_vec()
                    } else {
                        std::iter::once(value.to_string()).chain(words[at + 1..].iter().cloned()).collect()
                    };
                    let first = module.first().map(String::as_str).unwrap_or_default();
                    if let Some((_, class)) = PYTHON_MODULES.iter().find(|(name, _)| *name == first) {
                        self.serves |= *class == SERVES;
                    } else if PYTHON_PROGRAMS.contains(&first) {
                        self.walk(&module, depth + 1, None);
                    } else {
                        self.walk(&module, depth + 1, Some("python"));
                    }
                    return;
                }
                Some('W' | 'X') if value.is_empty() => at += 1,
                _ => {}
            }
            at += 1;
        }
    }
}

pub fn serves_or_watches(command: &str) -> bool {
    let mut reader = Reader { serves: false, gave_up: false, script_depth: 0, script_chars: SCRIPT_CHARS };
    reader.read_line(command);
    reader.serves && !reader.gave_up
}

#[cfg(test)]
mod tests {
    use super::serves_or_watches;

    #[test]
    fn dev_servers_and_watchers_are_told_apart_from_commands_that_end() {
        for command in [
            "npm run dev",
            "pnpm dev",
            "yarn start:api",
            "npx vite",
            "vite",
            "next dev --turbo",
            "cd web && PORT=3000 npm run serve",
            "python -m http.server 8000",
            "python3 -m uvicorn app:main --reload",
            "uvicorn app:main",
            "cargo watch -x test",
            "flask run",
            "rails s",
            "jest --watch",
            "tsc -w",
            "bash -c 'npm run dev'",
            "nohup nodemon server.js",
            "sudo -u web gunicorn app:app",
        ] {
            assert!(serves_or_watches(command), "{command}");
        }
        for command in [
            "npm test",
            "npm run build",
            "cargo test",
            "sleep 30",
            "python script.py",
            "make all",
            "tsc --noEmit",
            "pytest -x tests/",
            "npm --version",
            "./server.sh",
        ] {
            assert!(!serves_or_watches(command), "{command}");
        }
    }
}
