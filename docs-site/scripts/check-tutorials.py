#!/usr/bin/env python3
"""Exercise the public quick starts with a built tyc and CPython 3.15."""

import os
import shlex
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

from verify_examples import DOCS_ROOT, extract_blocks

START = DOCS_ROOT / "getting-started"


def first_block(page: Path, language: str) -> str:
    blocks = extract_blocks(page.read_text(encoding="utf-8"))
    return next(body for lang, body, _ in blocks if lang == language) + "\n"


def check(compiler: Path, project: Path) -> None:
    env = dict(
        os.environ,
        TYC_NO_SYNC="1",
        TYC_NO_INTROSPECT="1",
        API_PORT="8080",
    )

    env.pop("API_URL", None)

    def run(*args, status=0, output=None, cwd=project):
        result = subprocess.run(
            args, cwd=cwd, env=env, capture_output=True, text=True, timeout=60
        )
        stream = result.stderr if status else result.stdout
        if result.returncode != status or (
            output is not None and stream.strip() != output
        ):
            raise SystemExit(
                f"{args} expected status {status}, output {output!r}, "
                f"got status {result.returncode}\n{result.stdout}{result.stderr}"
            )
        return stream

    run(compiler, "init")
    generated = tomllib.loads((project / "typhon.toml").read_text())
    for page in ("hello-world.mdx", "project-layout.mdx"):
        defaults = tomllib.loads(first_block(START / page, "toml"))
        for section, config in defaults.items():
            for key, value in config.items():
                if key != "name" and generated[section][key] != value:
                    raise SystemExit(
                        f"{page} has a stale default for [{section}] {key}"
                    )

    def build(page: Path):
        print(f"Testing {page.name}", flush=True)
        (project / "src/main.ty").write_text(
            first_block(page, "python"), encoding="utf-8"
        )
        if page.name == "first-program.mdx":
            error = run(compiler, "build", status=1)
            if "tyc::comptime" not in error or "API_URL" not in error:
                raise SystemExit(f"Expected a missing API_URL diagnostic, got {error}")
            env["API_URL"] = "https://example.com"
        run(compiler, "check", "src/")
        run(compiler, "build")

    build(Path(__file__).resolve().parents[2] / "README.md")
    run(compiler, "run", output="missing: config.toml")
    run("python3.15", "build/main.py", output="missing: config.toml")

    build(START / "hello-world.mdx")
    run("python3.15", "build/main.py", output="Hello, world")
    # Check the actual documented flags, including any changes to them.
    examples = extract_blocks((START / "hello-world.mdx").read_text())
    commands = [
        shlex.split(line, comments=True)
        for lang, body, _ in examples
        if lang == "bash"
        for line in body.splitlines()
        if line.startswith("tyc run")
    ]
    if len(commands) != 2:
        raise SystemExit(
            "Expected both VM and temporary compiled runs in hello-world.mdx"
        )
    for command in commands:
        run(compiler, *command[1:], output="Hello, world")
    api = project / "src/api.ty"
    api.write_text('print("selected api")\n')
    layout = (START / "project-layout.mdx").read_text()
    entry = next(
        token
        for token in layout.split("`")
        if token.endswith("api.py") and token.startswith("tyc run ")
    )
    run(compiler, *shlex.split(entry)[1:], output="selected api")
    api.unlink()

    build(START / "first-program.mdx")
    run(
        "python3.15",
        "-c",
        "from main import User; print(User(id=1, name='alice').email)",
        output="None",
        cwd=project / "build",
    )
    run(
        "python3.15",
        "build/main.py",
        "42",
        output="user-42 <u42@example.com> — 2 posts, 1 notifs",
    )
    run("python3.15", "build/main.py", "0", status=4, output="missing: user 0")
    run("python3.15", "build/main.py", status=2, output="error: usage: main <user_id>")

    build(DOCS_ROOT / "recipes/cli-application.mdx")
    run("python3.15", "build/main.py", "42", output="user-42")
    run(
        "python3.15",
        "build/main.py",
        "abc",
        status=2,
        output="error: not a number: abc",
    )
    run("python3.15", "build/main.py", "0", status=4, output="missing: user 0")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="tutorials-") as tmp:
        check(Path(sys.argv[1]).resolve(strict=True), Path(tmp))
