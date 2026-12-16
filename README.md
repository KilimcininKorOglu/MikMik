# Dario Code

Dario Code (`dario`) is a native Rust implementation of the Claude Code CLI, compatible with Claude Code 2.1.346.

Run `dario --continue` in any existing Claude Code project to pick up where you left off. Your `CLAUDE.md` files, permission rules, hooks, plugins, skills, and MCP servers work as they are. No Node.js or Bun runtime is needed, and Anthropic telemetry is removed.

## Benchmarks

Paired offline runs (`--model haiku`, excluding model inference time) against Claude Code 2.1.346 across 42 workloads on three hosts: macOS arm64 (Mac Studio), Linux arm64, and Linux x86_64. Dario was faster with lower peak memory across all 126 host-workload pairs.

### Core workloads (macOS arm64 medians)

| Workload | Dario Code | Claude Code 2.1.346 | Speedup / savings |
| --- | ---: | ---: | ---: |
| First prompt (`tui-startup`) | 70.8 ms | 111.0 ms | 1.6x faster (3.4x less RSS) |
| Resume 2,002 messages (`resume-large`) | 139.3 ms | 159.5 ms | 1.15x faster (1.6x less RSS) |
| Open `agents` view with 5 sessions | 49.2 ms | 93.7 ms | 1.9x faster |
| 5-agent message relay (`a2a-dm-5`) | 415.7 ms | 6,083.0 ms | 14.6x faster |
| Glob 1,500 files (`tool-glob-1500`) | 110.6 ms | 221.8 ms | 2.0x faster |
| Grep 1,500 files (`tool-grep-1500`) | 212.3 ms | 358.2 ms | 1.7x faster |
| Read 20 files (`tool-read-20`) | 181.6 ms | 307.1 ms | 1.7x faster |
| Edit 20 files (`tool-edit-20`) | 227.9 ms | 319.7 ms | 1.4x faster |
| 3 background sessions idle for 30 s (CPU) | 80 ms | 350 ms | 4.4x less CPU |
| 3 background sessions idle for 30 s (RSS) | 284.9 MiB | 1,031.6 MiB | 3.6x less memory |
| CLI version exit (`version`, RSS) | 17.7 MiB | 90.6 MiB | 5.1x less memory |

On Linux arm64 and x86_64, `tui-startup` drops to 32.8 ms (vs 102.7 ms on arm64) and common file tools (`glob`, `grep`, `read`) run 2.5x to 2.9x faster.

### macOS Computer Use (paired against 2.1.346)

| Operation | Dario Code | Claude Code 2.1.346 | Speedup |
| --- | ---: | ---: | ---: |
| Helper spawn (`cu-helper-spawn`) | 15.3 ms | 160.1 ms | 10.5x faster |
| Standalone MCP to 41 tools | 153.0 ms | 334.9 ms | 2.2x faster |
| List windows (`app_list_windows`) | 19.0 ms | 37.5 ms | 2.0x faster |
| Screenshot scale 1 (`app_screenshot`) | 161.7 ms | 235.1 ms | 1.45x faster |
| Background click (`app_click`) | 138.7 ms | 196.3 ms | 1.4x faster |
| Background scroll (`app_scroll`) | 34.0 ms | 74.5 ms | 2.2x faster |

Peak RSS during live Computer Use sessions sits around 98 to 113 MiB, compared to 264 to 335 MiB in Claude Code 2.1.346.

## Install

Prebuilt binaries are published on GitHub Releases for macOS (`arm64`, `x64`), Linux (`x64`, `arm64`, glibc and musl), and Windows (`x64`, `arm64`), verified with SHA-256 checksums.

### macOS and Linux

```sh
curl -fsSL https://raw.githubusercontent.com/dario-codes/dario/main/install.sh | sh
```

Installs `dario` to `~/.local/bin/dario` and asks whether you also want `claude` to launch Dario. To control that without prompting:

```sh
# Install only `dario` (leave existing `claude` untouched)
curl -fsSL https://raw.githubusercontent.com/dario-codes/dario/main/install.sh | sh -s -- --no-alias-claude

# Also alias `claude` -> `dario` (backs up any existing `claude` binary)
curl -fsSL https://raw.githubusercontent.com/dario-codes/dario/main/install.sh | sh -s -- --alias-claude
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/dario-codes/dario/main/install.ps1 | iex
```

### Updating and uninstalling

Update in place from GitHub Releases (verifies `manifest.json` SHA-256 before replacing the binary):

```sh
dario update
```

Remove Dario and restore any backed-up `claude` binary:

```sh
curl -fsSL https://raw.githubusercontent.com/dario-codes/dario/main/install.sh | sh -s -- --uninstall
```

### Running side by side with Claude Code

Start a new session with `dario`, or resume one with `dario --resume` or `dario --continue`. Sign in with `dario auth login` if you are not already authenticated.

Both binaries read and write `~/.claude/` and `~/.claude.json`, so sessions, hooks, skills, and MCP servers move back and forth. Set `CLAUDE_CONFIG_DIR` if you want an isolated profile.

### Build from source

Requires Rust 1.100+ and a C/C++ toolchain (Xcode Command Line Tools on macOS, `cc`/`clang` on Linux, MSVC on Windows).

On macOS and Linux:

```sh
cargo build --release --locked --bin claude
sh install.sh --local target/release/claude --no-alias-claude
export PATH="$HOME/.local/bin:$PATH"
```

On Windows (PowerShell):

```powershell
cargo build --release --locked --bin claude
.\install.ps1 -Local .\target\release\claude.exe -NoAliasClaude
```

## What is included

- Interactive and fullscreen terminal UI, prompt history search, `/diff`, `/compact`, `/rewind`, `/agents`, `/workflows`, `/mcp`, `/plugin`, `/schedule`, `/config`, and screen-reader mode.
- Built-in tools (`Read`, `Edit`, `Write`, `Bash`, `Glob`, `Grep`, `NotebookEdit`, `WebFetch`, `WebSearch`, `Task`, `Cron*`, `Monitor`) with embedded `bfs`, `ugrep`, and `ripgrep`.
- Permission modes (`default`, `acceptEdits`, `plan`, `dontAsk`, `auto`, `bypassPermissions`), Bash AST safety analysis, OS sandboxing (`sandbox-exec` on macOS, `bwrap`/`socat` on Linux), and hooks.
- MCP client and server (`stdio`, SSE, Streamable HTTP, OAuth/XAA, connector tasks), plugins, marketplaces, skills, mods, Code Mode, Remote Control, and macOS Computer Use.
- First-party Anthropic API, Amazon Bedrock, Google Vertex AI, and Microsoft Foundry providers.

## Deliberate differences

- **No telemetry.** All Anthropic telemetry, analytics, and remote GrowthBook feature-flag fetches are stripped.
- **Safer crash recovery.** Before any tool with side effects runs, Dario writes a durable safety marker and audit entry so a crash leaves the call marked pending rather than letting `--resume` silently drop or rerun it. `~/.claude.json` uses `F_FULLFSYNC` on macOS.
- **Stricter file deny rules.** `Write(...)` deny rules are enforced rather than advisory, `Edit(...)` deny rules follow symlinks to their real target, and bare `Edit` / `Edit(*)` denies also block Bash file redirections.
- **No on-disk PowerShell command staging on Windows.** Pre-started PowerShell helpers receive commands over a private pipe instead of a signed file in `session-env/`.
- **Branding.** Welcome banners and window titles identify the binary as `Dario Code`.

## Testing

Run the Rust unit and integration test suite:

```sh
cargo test --locked --bin claude
```

## Contributing

Issues and pull requests are welcome. Include the command, flags, and minimal reproducer for bug reports. Changes should not weaken existing permission or sandbox checks.

## License

MIT. See [Cargo.toml](Cargo.toml).

Dario Code is an independent open-source project. It is not affiliated with, sponsored by, or endorsed by Anthropic.
