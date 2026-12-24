#!/usr/bin/env python3
"""Collect the notices for the libraries shipped in one tyc target archive.

Run from the repository root with TARGET and an empty output directory.
Build scripts, proc macros and dev dependencies run on the build host only.
Typhon and its in-tree Ruff fork are covered by LICENSE and LICENSE-ruff.
"""

import json
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run(*cmd):
    return subprocess.check_output(cmd, cwd=ROOT / "tyc", encoding="utf-8")


def libraries(target):
    tree = run(
        "cargo",
        "tree",
        "--locked",
        "--target",
        target,
        "-p",
        "tyc",
        "--prefix",
        "none",
        "--edges",
        "normal,no-proc-macro",
        "--format",
        "{p}",
    )
    selected = {tuple(line.split()[:2]) for line in tree.splitlines()}
    metadata = json.loads(
        run(
            "cargo",
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            target,
        )
    )
    for package in metadata["packages"]:
        key = (package["name"], "v" + package["version"])
        if key in selected:
            selected.remove(key)
            if package["source"] is not None:
                yield package
    if selected:
        raise SystemExit(f"Missing Cargo metadata for {sorted(selected)}")


def collect(target, out):
    rust = Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust"
    out.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(rust / "COPYRIGHT-library.html", out / "COPYRIGHT-library.html")
    notices = {}
    for pkg in libraries(target):
        name = f"{pkg['name']} {pkg['version']}"
        crate = Path(pkg["manifest_path"]).parent
        files = sorted(
            path
            for path in crate.rglob("*")
            if path.is_file()
            and path.name.upper().startswith(
                ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE")
            )
        )
        # These two releases offer Apache 2.0 but omit its full text.
        if name in {"backtrace-ext 0.2.1", "siphasher 1.0.3"}:
            files.append(rust / "licenses/Apache-2.0.txt")
        if not files or not pkg["license"]:
            raise SystemExit(f"Review the missing licensing information for {name}")
        for path in files:
            body = path.read_text(encoding="utf-8").strip()
            if not body:
                raise SystemExit(f"Empty license file for {name}: {path}")
            notices.setdefault(body, []).append(f"{name} ({pkg['license']})")

    with (out / "THIRD-PARTY-NOTICES.txt").open("w", encoding="utf-8") as stream:
        print(f"Third-party Rust crates in tyc for {target}", file=stream)
        print("See COPYRIGHT-library.html for the Rust standard library.", file=stream)
        for body, names in notices.items():
            print(
                "\n" + "=" * 72,
                "\n".join(sorted(names)),
                "",
                body,
                sep="\n",
                file=stream,
            )


if __name__ == "__main__":
    target, destination = sys.argv[1:]
    collect(target, Path(destination))
