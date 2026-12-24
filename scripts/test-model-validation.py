#!/usr/bin/env python3
"""Exercise Pydantic validation with the same interpreter on both CLI paths."""

import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parent.parent
TYC = Path(os.environ.get("TYC", ROOT / "tyc/target/release/tyc")).resolve()
MODEL = """from pydantic import field_validator
print("start")

model Child:
    age: int

    @field_validator("age")
    @classmethod
    def positive(cls, value: int) -> int:
        if value <= 0:
            raise ValueError("age must be positive")
        return value

model Parent:
    child: Child
"""
CASES = [
    ("coercion", '{"child":{"age":"42"}}', None),
    ("missing", '{"child":{}}', "missing"),
    ("invalid", '{"child":{"age":"abc"}}', "int_parsing"),
    ("extra", '{"child":{"age":13,"unknown":0}}', "extra_forbidden"),
    ("validator", '{"child":{"age":-1}}', "age must be positive"),
]


def verify(root: Path, name: str, flag: str, error: str | None) -> None:
    run = subprocess.run(
        [TYC, "run", "--python", sys.executable, *([flag] if flag else [])],
        cwd=root,
        env=dict(os.environ, TYC_NO_SYNC="1", TYC_NO_INTROSPECT="1"),
        capture_output=True,
        text=True,
        timeout=45,
    )
    if flag == "--no-fallback":
        # Refuse before even the print above the model declaration.
        ok = run.returncode != 0 and not run.stdout and "Pydantic" in run.stderr
    elif error:
        ok = (
            run.returncode != 0
            and run.stdout == "start\n"
            and "ValidationError" in run.stderr
            and error in run.stderr
        )
    else:
        ok = run.returncode == 0 and run.stdout == "start\n43\n"
    if not ok:
        raise AssertionError((name, flag, run.returncode, run.stdout, run.stderr))
    print("PASS", name, flag or "default")


def main() -> None:
    with TemporaryDirectory() as temp:
        root = Path(temp)
        (root / "src").mkdir()
        (root / "typhon.toml").write_text(
            '[project]\nname="modelcheck"\nversion="0.1.0"\nsrc="src"\nout="build"\n'
            '[python]\ntarget="3.13"\n[emit]\nmodel-extra="forbid"\n',
            encoding="utf-8",
        )
        for name, arg, error in CASES:
            (root / "src/main.ty").write_text(
                MODEL + f"\nprint(Parent.model_validate({arg}).child.age + 1)\n",
                encoding="utf-8",
            )
            for flag in ("", "--compile", "--no-fallback"):
                verify(root, name, flag, error)


if __name__ == "__main__":
    main()
