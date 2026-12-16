use super::*;

thread_local! {
    pub(super) static ENTRYPOINT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn with_entrypoint<T>(value: &str, body: impl FnOnce() -> T) -> T {
    ENTRYPOINT.with(|slot| *slot.borrow_mut() = Some(value.to_string()));
    let out = body();
    ENTRYPOINT.with(|slot| *slot.borrow_mut() = None);
    out
}

fn shell(other_apps_data: &[&str]) -> Shell {
    Shell {
        exec_path: "/x/claude".to_string(),
        local_bin: PathBuf::from("/Users/me/.local/bin"),
        windows: false,
        own_path_first: true,
        zsh_subshell: true,
        argv0_only: false,
        other_apps_data: other_apps_data.iter().map(PathBuf::from).collect(),
    }
}

#[cfg(unix)]
#[test]
fn the_snapshot_shadows_find_grep_and_rg_with_the_reference_text() {
    assert_eq!(snapshot_section(&shell(&[]), &Ripgrep::Embedded, true), include_str!("fixtures/section-plain.sh"));
    assert_eq!(snapshot_section(&shell(&[]), &Ripgrep::Embedded, false), include_str!("fixtures/section-rg-only.sh"));
}

#[cfg(unix)]
#[test]
fn the_find_and_grep_functions_leave_other_apps_data_out_as_the_reference_does() {
    let data = [
        "/Users/me/Library/Containers",
        "/Users/me/Library/Group Containers",
        "/private/var/me/Library/Containers",
        "/private/var/me/Library/Group Containers",
    ];
    assert_eq!(snapshot_section(&shell(&data), &Ripgrep::Embedded, true), include_str!("fixtures/section-containers.sh"));
}

#[cfg(unix)]
#[test]
fn with_the_rollout_keys_off_the_functions_read_the_exec_path_variable() {
    let mut shell = shell(&["/Users/me/Library/Containers", "/Users/me/Library/Group Containers"]);
    shell.own_path_first = false;
    shell.zsh_subshell = false;
    assert_eq!(snapshot_section(&shell, &Ripgrep::Embedded, true), include_str!("fixtures/section-gates-off.sh"));
}

#[test]
fn on_windows_rg_runs_through_argv0_and_the_git_bash_path() {
    let shell = Shell {
        exec_path: r"C:\Program Files\claude.exe".to_string(),
        local_bin: PathBuf::from(r"C:\Users\me\.local\bin"),
        windows: true,
        own_path_first: true,
        zsh_subshell: false,
        argv0_only: true,
        other_apps_data: Vec::new(),
    };
    assert_eq!(snapshot_section(&shell, &Ripgrep::Embedded, false), include_str!("fixtures/section-windows-rg.sh"));
}

#[test]
fn a_configured_system_ripgrep_is_aliased_only_where_no_rg_exists() {
    let text = snapshot_section(&shell(&[]), &Ripgrep::System("/opt/my rg/rg".to_string()), false);
    assert_eq!(
        text,
        "# Check for rg availability\nif ! 'hash' rg 2>/dev/null && ! 'typeset' -f rg >/dev/null 2>&1; then\n  alias rg=''\\''/opt/my rg/rg'\\'''\nfi\n"
    );
}

#[test]
fn naming_glob_or_grep_at_launch_or_a_local_agent_entrypoint_turns_the_shadowing_off() {
    let list = |items: &[&str]| items.iter().map(|item| item.to_string()).collect::<Vec<_>>();
    assert!(!names_search_tool(&list(&["Bash,Read"]), &list(&["Bash(git:*)"])));
    assert!(names_search_tool(&list(&["Bash,Glob"]), &[]));
    assert!(names_search_tool(&list(&["Bash Grep"]), &[]));
    assert!(names_search_tool(&[], &list(&["Grep(src/**)"])));
    assert!(names_search_tool(&[], &list(&["Read, Glob"])));
    assert!(!names_search_tool(&[], &list(&["GrepTool"])));
    assert!(gate(true, false, None));
    assert!(gate(true, false, Some("cli")));
    assert!(!gate(false, false, None));
    assert!(!gate(true, true, None));
    assert!(!gate(true, false, Some("local-agent")));
}

#[test]
fn with_the_search_tools_the_agent_prompts_name_glob_and_grep() {
    let explore = with_search_tools(include_str!("../../assets/subagent/explore.txt"));
    assert!(explore.contains("Guidelines:\n- Use Glob for broad file pattern matching\n- Use Grep for searching file contents with regex\n"));
    assert!(explore.contains("- Use Bash ONLY for read-only operations (ls, git status, git log, git diff, find, cat, head, tail)\n"));
    let plan = with_search_tools(include_str!("../../assets/subagent/plan.txt"));
    assert!(plan.contains("   - Find existing patterns and conventions using Glob, Grep, and Read\n"));
    assert!(plan.contains("   - Use Bash ONLY for read-only operations (ls, git status, git log, git diff, find, cat, head, tail)\n"));
    let guide = with_search_tools(include_str!("../../assets/main_agent/claude_code_guide.txt"));
    assert!(guide.contains("7. Reference local project files (CLAUDE.md, .claude/ directory) when relevant using Read, Glob, and Grep\n"));
    for text in [&explore, &plan, &guide] {
        assert!(!text.contains("`find`") && !text.contains("`grep`"));
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
type Initializer = extern "C" fn(std::ffi::c_int, *const *const std::ffi::c_char, *const *const std::ffi::c_char);

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[used]
#[cfg_attr(target_os = "linux", link_section = ".init_array")]
#[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
static RUN_AS_TOOL: Initializer = {
    extern "C" fn run_as_tool(argc: std::ffi::c_int, argv: *const *const std::ffi::c_char, envp: *const *const std::ffi::c_char) {
        if started_as().is_none() {
            return;
        }
        let all = initializers();
        if let Some(at) = all.iter().position(|initializer| *initializer as usize == run_as_tool as *const () as usize) {
            for later in &all[at + 1..] {
                later(argc, argv, envp);
            }
        }
        dispatch();
    }
    run_as_tool
};

#[cfg(target_os = "macos")]
fn initializers() -> Vec<Initializer> {
    use std::ffi::{c_char, c_ulong, c_void, CStr};
    unsafe extern "C" {
        #[allow(non_upper_case_globals)]
        safe static _mh_execute_header: u8;
        fn getsectiondata(header: *const c_void, segment: *const c_char, section: *const c_char, size: *mut c_ulong) -> *mut u8;
    }
    let header = &raw const _mh_execute_header;
    let section = |segment: &CStr, name: &CStr| -> &'static [u8] {
        let mut size: c_ulong = 0;
        // SAFETY: the header is this executable's; the section, when
        // present, is `size` bytes of it, mapped for the process's life.
        let data = unsafe { getsectiondata(header.cast(), segment.as_ptr(), name.as_ptr(), &mut size) };
        if data.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(data, size as usize) } }
    };
    let mut all: Vec<Initializer> = section(c"__TEXT", c"__init_offsets")
        .chunks_exact(4)
        .map(|offset| {
            let offset = u32::from_ne_bytes(offset.try_into().unwrap()) as usize;
            // SAFETY: each offset is an initializer's, from the header.
            unsafe { std::mem::transmute::<*const u8, Initializer>(header.add(offset)) }
        })
        .collect();
    for segment in [c"__DATA_CONST", c"__DATA"] {
        all.extend(section(segment, c"__mod_init_func").chunks_exact(std::mem::size_of::<usize>()).map(|pointer| {
            // SAFETY: each pointer is an initializer's, rebased by the loader.
            unsafe { std::mem::transmute::<usize, Initializer>(usize::from_ne_bytes(pointer.try_into().unwrap())) }
        }));
    }
    all
}

#[cfg(target_os = "linux")]
fn initializers() -> Vec<Initializer> {
    unsafe extern "C" {
        safe static __init_array_start: Initializer;
        safe static __init_array_end: Initializer;
    }
    let start = &raw const __init_array_start;
    let count = ((&raw const __init_array_end) as usize - start as usize) / std::mem::size_of::<Initializer>();
    // SAFETY: the linker's bounds of the executable's `.init_array`.
    unsafe { std::slice::from_raw_parts(start, count) }.to_vec()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn search_tree(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("claude-es-{name}-{}", uuid::Uuid::new_v4().simple()));
    for dir in ["sub", ".hidden", ".git"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(root.join("ignored.txt"), "needle in ignored\n").unwrap();
    std::fs::write(root.join("sub/visible.txt"), "needle visible\n").unwrap();
    std::fs::write(root.join(".hidden/h.txt"), "needle hidden\n").unwrap();
    std::fs::write(root.join(".git/config"), "needle vcs\n").unwrap();
    std::fs::write(root.join("bin.dat"), b"needle\0binary\n").unwrap();
    crate::platform::canonicalize(&root).unwrap()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sorted_lines(bytes: &[u8]) -> Vec<String> {
    let mut lines: Vec<String> = String::from_utf8_lossy(bytes).lines().map(str::to_string).collect();
    lines.sort();
    lines
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "current_thread")]
async fn a_bash_call_runs_find_and_grep_as_the_embedded_bfs_and_ugrep() {
    let root = search_tree("bash");
    let rt = std::sync::Arc::new(crate::tools::Runtime::for_test_session(&root));
    let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let run = |command: &str| {
        crate::tools::bash::execute_foreground_capture(rt.clone(), serde_json::json!({ "command": command }), "toolu_es", tx.clone())
    };

    let grep = run("grep -r needle . | LC_ALL=C sort").await.unwrap();
    assert_eq!(sorted_lines(&grep.stdout), [".hidden/h.txt:needle hidden", "sub/visible.txt:needle visible"]);

    let find = run("find . -name '*.txt' -printf '%p %y\\n'").await.unwrap();
    assert_eq!(sorted_lines(&find.stdout), ["./.hidden/h.txt f", "./ignored.txt f", "./sub/visible.txt f"]);

    let bare = run("find -regex '.*/vis.*\\.txt'").await.unwrap();
    assert_eq!(String::from_utf8_lossy(&bare.stdout), "./sub/visible.txt\n");

    let execpath = run(&format!("printf '%s' \"${EXECPATH_ENV}\"")).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&execpath.stdout), exec_path().to_string_lossy());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_section(section: &str, cwd: &Path, script: &str) -> std::process::Output {
    let empty = std::env::temp_dir().join(format!("claude-es-path-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&empty).unwrap();
    let output = std::process::Command::new("/bin/bash")
        .args(["-c", &format!("{section}{script}")])
        .current_dir(cwd)
        .env("PATH", &empty)
        .env_remove("ARGV0")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir(&empty);
    output
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn this_binary(other_apps_data: Vec<PathBuf>) -> Shell {
    Shell {
        exec_path: exec_path().to_string_lossy().into_owned(),
        local_bin: PathBuf::from("/nonexistent/.local/bin"),
        windows: false,
        own_path_first: true,
        zsh_subshell: true,
        argv0_only: false,
        other_apps_data,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn without_a_system_rg_the_snapshot_runs_the_embedded_ripgrep() {
    let root = search_tree("rg");
    let section = snapshot_section(&this_binary(Vec::new()), &Ripgrep::Embedded, false);
    let out = run_section(&section, &root, "type -t rg; version=$(rg --version); printf '%s\\n' \"${version%%$'\\n'*}\"; rg --no-config -l needle .");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "function\nripgrep 14.1.1 (rev 1ed812db0c)\n./sub/visible.txt\n", "{}", String::from_utf8_lossy(&out.stderr));
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn find_and_grep_from_above_other_apps_data_skip_it_and_say_so() {
    let home = search_tree("containers");
    let data = [home.join("Library/Containers"), home.join("Library/Group Containers")];
    for folder in &data {
        std::fs::create_dir_all(folder.join("app")).unwrap();
        std::fs::write(folder.join("app/needle.txt"), "needle app data\n").unwrap();
    }
    std::fs::write(home.join("Library/needle.txt"), "needle library\n").unwrap();
    let section = snapshot_section(&this_binary(data.to_vec()), &Ripgrep::Embedded, true);
    let told = |tool: &str| format!("{tool}: skips ~/Library/Containers and ~/Library/Group Containers (data from other apps). To search one, give its path.\n");

    let find = run_section(&section, &home, "find . -name needle.txt");
    assert_eq!(String::from_utf8_lossy(&find.stdout), "./Library/needle.txt\n");
    assert_eq!(String::from_utf8_lossy(&find.stderr), told("find"));

    let grep = run_section(&section, &home, "grep -rl needle .");
    assert_eq!(sorted_lines(&grep.stdout), [".hidden/h.txt", "Library/needle.txt", "sub/visible.txt"]);
    assert_eq!(String::from_utf8_lossy(&grep.stderr), told("grep"));

    let rg = run_section(&section, &home, "rg -l needle .");
    assert_eq!(sorted_lines(&rg.stdout), ["./Library/needle.txt", "./sub/visible.txt"]);
    assert_eq!(String::from_utf8_lossy(&rg.stderr), told("rg"));

    let files = run_section(&section, &home.join("Library"), "rg --files .");
    assert_eq!(sorted_lines(&files.stdout), ["./needle.txt"]);
    assert_eq!(String::from_utf8_lossy(&files.stderr), told("rg"));

    let explicit = run_section(&section, &home, "rg -l needle 'Library/Group Containers'");
    assert_eq!(sorted_lines(&explicit.stdout), ["Library/Group Containers/app/needle.txt"]);
    assert!(explicit.stderr.is_empty());

    let stdin = run_section(&section, &home, "printf 'needle\\n' | rg needle");
    assert_eq!(sorted_lines(&stdin.stdout), ["needle"]);
    assert!(stdin.stderr.is_empty());

    let named = run_section(&section, &home, "find Library/Containers -name needle.txt");
    assert_eq!(String::from_utf8_lossy(&named.stdout), "Library/Containers/app/needle.txt\n");
    assert!(named.stderr.is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_local_agent_session_keeps_glob_and_grep_and_a_default_one_hides_them() {
    const EXPLORE: &str = include_str!("../../assets/subagent/explore.txt");
    const PLAN: &str = include_str!("../../assets/subagent/plan.txt");
    const LONG_LIST: &str = "- IMPORTANT: Avoid using this tool to run `find`, `grep`, `cat`, `head`, `tail`, `sed`, `awk`, or `echo` commands";
    let policy = crate::permissions::PermissionPolicy::new(crate::permissions::Mode::Default, &[], &[], &[], std::env::temp_dir(), Vec::new(), false);
    let pool = crate::tool_pool::Pool { is_print: true, single_shot: true, bare: false, tools_arg: None, disable_slash_commands: false, web_fetch_routed: false };
    let model = "claude-opus-5-5";
    let session = || {
        let enabled = pool.enabled(model, &policy);
        let defs = pool.build(model, "default", &policy, &enabled, Vec::new());
        let declared: Vec<String> = defs.iter().map(|def| def.name.clone()).collect();
        let bash = defs.iter().find(|def| def.name == "Bash").map(|def| def.description.clone()).unwrap_or_default();
        (enabled, declared, bash)
    };
    let search = |names: &[String]| ["Glob", "Grep"].map(|tool| names.iter().any(|name| name == tool));

    let (enabled, declared, bash) = session();
    assert_eq!(search(&enabled), [false, false]);
    assert_eq!(search(&declared), [false, false]);
    assert!(bash.contains("- IMPORTANT: Avoid using this tool to run `cat`, `head`"), "{bash}");
    assert_eq!(prompt_wording(EXPLORE), EXPLORE);
    assert_eq!(prompt_wording(PLAN), PLAN);

    with_entrypoint("local-agent", || {
        let (enabled, declared, bash) = session();
        assert_eq!(search(&enabled), [true, true]);
        assert_eq!(search(&declared), [true, true]);
        assert!(bash.contains(LONG_LIST), "{bash}");
        assert!(prompt_wording(EXPLORE).contains("Guidelines:\n- Use Glob for broad file pattern matching\n- Use Grep for searching file contents with regex\n"));
        assert!(prompt_wording(PLAN).contains("   - Find existing patterns and conventions using Glob, Grep, and Read\n"));
        assert_eq!(guide_tools(), ["Glob", "Grep", "Read", "WebFetch", "WebSearch"]);
    });
    assert_eq!(guide_tools(), ["Bash", "Read", "WebFetch", "WebSearch"]);
}
