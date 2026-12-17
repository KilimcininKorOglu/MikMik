#!/usr/bin/env python3
"""Stamp the npm packages for a claude-rust release.

Mirrors how `@anthropic-ai/claude-code` ships on npm (2.1.337): one wrapper
package whose `bin` is `bin/claude.exe` and whose postinstall links the native
binary there, plus one package per platform key carrying only the binary,
restricted by `os`/`cpu`/`libc` and listed in the wrapper's
`optionalDependencies` (reference order below).

  build.py --package @scope/claude-rust --version 2.1.337 \
           --dist DIR --out OUT

DIR holds `<platform>/dario[.exe]` (the release bucket's version directory
works). OUT receives one directory per package; publish the platform
packages first, then OUT/main.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent

# platform key -> (os, cpu, libc); order of the reference optionalDependencies.
PLATFORMS = {
    "darwin-arm64": ("darwin", "arm64", None),
    "darwin-x64": ("darwin", "x64", None),
    "linux-x64": ("linux", "x64", "glibc"),
    "linux-arm64": ("linux", "arm64", "glibc"),
    "linux-x64-musl": ("linux", "x64", "musl"),
    "linux-arm64-musl": ("linux", "arm64", "musl"),
    "win32-x64": ("win32", "x64", None),
    "win32-arm64": ("win32", "arm64", None),
}

PACKAGE_NAME = re.compile(r"^@[a-z0-9][a-z0-9._-]*/[a-z0-9][a-z0-9._-]*$")


def stamp(text: str, values: dict[str, str]) -> str:
    for token, value in values.items():
        text = text.replace(token, value)
    leftover = re.findall(r"__[A-Z]+__", text)
    if leftover:
        raise SystemExit(f"unreplaced template tokens: {sorted(set(leftover))}")
    return text


def write_json(path: Path, document: dict) -> None:
    path.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--package", required=True, help="wrapper package name, e.g. @scope/claude-rust")
    parser.add_argument("--version", required=True)
    parser.add_argument("--dist", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()

    if not PACKAGE_NAME.match(args.package):
        raise SystemExit(f"--package must be a scoped npm name like @scope/claude-rust, got {args.package!r}")
    if args.package.startswith("@anthropic-ai/"):
        raise SystemExit("refusing to stamp packages under the @anthropic-ai scope")

    missing = [
        key for key in PLATFORMS
        if not (args.dist / key / ("dario.exe" if key.startswith("win32") else "dario")).is_file()
    ]
    if missing:
        raise SystemExit(f"missing platform binaries under {args.dist}: {', '.join(missing)}")

    if args.out.exists():
        shutil.rmtree(args.out)
    args.out.mkdir(parents=True)

    for key, (os_name, cpu, libc) in PLATFORMS.items():
        binary = "claude.exe" if key.startswith("win32") else "claude"
        values = {"__PACKAGE__": args.package, "__VERSION__": args.version, "__PLATFORM__": key, "__BINARY__": binary}
        target = args.out / key
        target.mkdir()
        document = json.loads(stamp((HERE / "platform" / "package.json").read_text(encoding="utf-8"), values))
        document["os"] = [os_name]
        document["cpu"] = [cpu]
        if libc is not None:
            # Right after `cpu`, where the reference packages put it.
            fields = list(document.items())
            at = next(i for i, (k, _) in enumerate(fields) if k == "cpu") + 1
            document = dict([*fields[:at], ("libc", [libc]), *fields[at:]])
        write_json(target / "package.json", document)
        (target / "README.md").write_text(
            stamp((HERE / "platform" / "README.md").read_text(encoding="utf-8"), values), encoding="utf-8"
        )
        source = "dario.exe" if os_name == "win32" else "dario"
        shutil.copy2(args.dist / key / source, target / binary)
        (target / binary).chmod(0o755)

    main_dir = args.out / "main"
    shutil.copytree(HERE / "main", main_dir)
    values = {"__PACKAGE__": args.package, "__VERSION__": args.version}
    for name in ("README.md", "bin/claude.exe"):
        path = main_dir / name
        path.write_text(stamp(path.read_text(encoding="utf-8"), values), encoding="utf-8")
    (main_dir / "bin" / "claude.exe").chmod(0o755)
    document = json.loads(stamp((main_dir / "package.json").read_text(encoding="utf-8"), values))
    document["optionalDependencies"] = {f"{args.package}-{key}": args.version for key in PLATFORMS}
    write_json(main_dir / "package.json", document)

    print("\n".join([*(str(args.out / key) for key in PLATFORMS), str(main_dir)]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
