#!/usr/bin/env python3
"""Run the handbook's CI and test examples with real Astral ty and pytest."""

import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

PAGES = Path(__file__).resolve().parents[1] / "docs-site/src/content/docs"


def python_blocks(page):
    content = (PAGES / page).read_text(encoding="utf-8")
    return re.findall(r"^```python\n(.*?)^```$", content, re.MULTILINE | re.DOTALL)


def test_project(compiler, root):
    project = root / "demo"
    env = dict(os.environ, TYC_NO_SYNC="1", TYC_NO_INTROSPECT="1")

    def run(*args, cwd=None, error=None):
        result = subprocess.run(
            args,
            cwd=cwd or project,
            env=env,
            capture_output=True,
            text=True,
            timeout=90,
        )
        log = result.stdout + result.stderr
        if error is None:
            ok = result.returncode == 0
        else:
            ok = result.returncode == 1 and "invalid-assignment" in log and error in log
        if not ok:
            raise SystemExit(f"{args} returned {result.returncode}\n{log}")

    print("Checking new projects and relative output paths", flush=True)
    run(compiler, "init", project.name, cwd=root)
    run(compiler, "check", "--with-ty")
    assert not (project / "pyproject.toml").exists()
    run(compiler, "ty", "--", "--error-on-warning")
    run(compiler, "build", "--with-ty")
    run(compiler, "ty", project.name, "--out", "build", cwd=root)
    run(compiler, "ty", "--out", "build", "--no-build", "--raw")
    run("ty", "check", "build/main.py")

    print("Checking that application diagnostics still fail the build", flush=True)
    bad = 'broken: int = "oops"\n'
    user_file = project / "build/typhon_runtime/user.py"
    user_file.write_text(bad)
    run(compiler, "ty", "--out", "build", "--no-build", error="user.py")
    user_file.unlink()
    copied = project / "src/copied.py"
    copied.write_text(bad)
    for args in (("ty",), ("build", "--with-ty"), ("check", "--with-ty")):
        run(compiler, *args, error="copied.py")
    copied.unlink()

    print("Testing handbook fixtures with Python and Typhon tests", flush=True)
    tests = project / "tests"
    tests.joinpath("test_main.py").write_text(python_blocks("recipes/ci.mdx")[0])
    run(compiler, "check", "--stubs", "src/")
    run(compiler, "build")
    env["PYTHONPATH"] = "build"
    run(sys.executable, "-m", "pytest", "tests/")
    tests.joinpath("test_main.py").unlink()
    (project / "src/users.ty").write_text(python_blocks("tour/error-handling.mdx")[0])
    python_test, typhon_test = python_blocks("recipes/testing.mdx")[:2]
    tests.joinpath("test_users.py").write_text(python_test)
    run(compiler, "build")
    run(sys.executable, "-m", "pytest", "tests/")
    tests.joinpath("test_users.py").unlink()
    tests.joinpath("test_users.ty").write_text(typhon_test)
    tests.joinpath("conftest.py").touch()
    run(compiler, "check", "src/", "tests/")
    run(compiler, "build", "tests/")
    run(sys.executable, "-m", "pytest", "build/tests/")
    del env["PYTHONPATH"]
    run(compiler, "build", "--with-ty")

    print("Checking packages with relative and qualified imports", flush=True)
    project = root / "package"
    run(compiler, "init", project.name, cwd=root)
    manifest = project / "typhon.toml"
    manifest.write_text(manifest.read_text().replace('out = "build"', 'out = "app"'))
    src = project / "src"
    (src / "__init__.ty").touch()
    (src / "helper.ty").write_text(
        "pub def get() -> Result[int, str]:\n    return Ok(42)\n"
    )
    (src / "main.ty").write_text(
        "from app.helper import get\nfrom .helper import get as local\nprint(get(), local())\n"
    )
    run(compiler, "check", "--with-ty")
    run(compiler, "ty")
    run(compiler, "build", "--with-ty")
    # A stale persistent package must not win over the fresh temporary one.
    (project / "app/helper.py").write_text("different_name = 0\n")
    run(compiler, "ty")
    run(compiler, "check", "--with-ty")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="ty check [ci] ") as tmp:
        test_project(Path(sys.argv[1]).resolve(strict=True), Path(tmp))
