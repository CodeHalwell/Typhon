"""Exercise the native CLI in a path with spaces using the active CPython."""

from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


def main() -> None:
    target = f"{sys.version_info.major}.{sys.version_info.minor}"
    if sys.argv[1:] != [target]:
        raise SystemExit(f"Expected one argument matching the active Python ({target})")

    exe = "tyc.exe" if sys.platform == "win32" else "tyc"
    tyc = Path(__file__).resolve().parents[1] / "tyc" / "target" / "debug" / exe
    # Explicit interpreter paths also exercise Windows installations where
    # the only executable is python.exe. Text mode normalises CRLF.
    compiled = ["--compile", "--python", sys.executable]

    def run(cwd: Path, *args: str) -> str:
        return subprocess.check_output(
            [tyc, *args], cwd=cwd, encoding="utf-8", timeout=60
        )

    with TemporaryDirectory(prefix="typhon smoke ") as tmp:
        root = Path(tmp)
        run(root, "init", "smoke")
        project = root / "smoke"
        manifest = project / "typhon.toml"
        config = manifest.read_text(encoding="utf-8")
        if 'target = "3.15"' not in config:
            raise SystemExit("Unexpected tyc init target")
        if target != "3.15":
            config = config.replace('target = "3.15"', f'target = "{target}"', 1)
            manifest.write_text(config, encoding="utf-8")

        run(project, "check")
        run(project, "build", "--no-sync")
        vm = run(project, "run", "--no-fallback")
        python = run(project, "run", *compiled, "--no-build")
        if vm != python or "doubled: 42" not in vm.splitlines():
            raise SystemExit(
                f"Unexpected scaffold output\nVM {vm!r}\nCPython {python!r}"
            )

        # A standalone script must not overwrite its imported main.ty when
        # staging a temporary build. Exercise the NaN ordering regression too.
        (root / "main.ty").write_text(
            'pub def rank() -> None:\n    print(sorted([float("nan"), 3, 1]))\n',
            encoding="utf-8",
        )
        (root / "app.ty").write_text(
            "from main import rank\nrank()\n", encoding="utf-8"
        )
        vm = run(root, "run", "--no-fallback", "app.ty")
        python = run(root, "run", *compiled, "app.ty")
        if vm != python or python.strip() != "[1, nan, 3]":
            raise SystemExit(
                f"Unexpected standalone output\nVM {vm!r}\nCPython {python!r}"
            )


if __name__ == "__main__":
    main()
