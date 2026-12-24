#!/usr/bin/env python3
"""Check rejected examples, byte-compile repairs and run selected offline examples."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from fnmatch import fnmatchcase
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1] / "corpus" / "compile-fail"
TIERS = {
    "offline": ("core", "stubs"),
    "stdlib": ("stdlib",),
    "installed": ("installed",),
    "all": ("core", "stubs", "stdlib", "installed"),
}
CODE = r"(?:tyc::[a-z][a-z0-9_]*|ty::[a-z][a-z0-9-]*)"
METADATA = re.compile(r"^# (expect|message|dependencies|run): (.+)$")
METADATA_KEY = re.compile(r"^\s*#\s*(expect|message|dependencies|run)\s*:")
FIX = re.compile(r"^ *# (fix|fix-json):(?: (.*))?$")
HEADERS = re.compile(
    r"^(?:(tyc::[a-z][a-z0-9_]*)(?:[ \t]+\([^\n]*\))?"
    r"|error\[([a-z][a-z0-9-]*)\]:[^\n]*)$",
    re.MULTILINE,
)
SOURCE_FRAME = re.compile(r"^\s*(?:\d+\s*[│|]|[·╭╰│|]|-->)")
MANIFEST = """\
[project]
name = "compile-fail-demo"
version = "0.1.0"
src = "src"
out = "build"

[python]
target = "3.13"

[emit]
format = false

[strictness]
no-implicit-any = true
exhaustive-match = "error"
unintrospectable-dependency = "error"

[dependencies]
"""


@dataclass(frozen=True)
class Case:
    path: Path
    expected: Counter[str]
    message: str
    dependencies: tuple[str, ...]
    invalid: str
    repaired: str
    run_offline: bool

    @property
    def name(self):
        return self.path.relative_to(ROOT).as_posix()

    @property
    def group(self):
        return self.path.relative_to(ROOT).parts[0]


def read_case(path):
    lines = path.read_text(encoding="utf-8").splitlines()
    if not lines or not lines[0].startswith("# expect: "):
        raise ValueError(f"{path}: first line must declare '# expect: …'")
    metadata = {}
    for line in lines:
        match = METADATA.fullmatch(line)
        if match is None:
            break
        key, value = match.groups()
        if key in metadata:
            raise ValueError(f"{path}: duplicate {key!r} declaration")
        if not value.strip():
            raise ValueError(f"{path}: empty {key!r} declaration")
        metadata[key] = value
    for line in lines[len(metadata) :]:
        if match := METADATA_KEY.match(line):
            raise ValueError(
                f"{path}: '{match[1]}' belongs in the contiguous fixture header"
            )
    codes = re.split(r",\s*", metadata["expect"])
    if any(re.fullmatch(CODE, code) is None for code in codes):
        raise ValueError(f"{path}: invalid diagnostic code in {codes}")
    group = path.relative_to(ROOT).parts[0]
    namespace = "ty::" if group == "stdlib" else "tyc::"
    if any(not code.startswith(namespace) for code in codes):
        raise ValueError(f"{path}: {group} cases must expect {namespace} diagnostics")
    dependencies = (
        tuple(re.split(r",\s*", metadata["dependencies"]))
        if "dependencies" in metadata
        else ()
    )
    if group == "installed" and not dependencies:
        raise ValueError(f"{path}: installed cases must declare dependencies")
    if group != "installed" and dependencies:
        raise ValueError(f"{path}: only installed cases declare dependencies")
    if "run" in metadata:
        if metadata["run"] != "offline":
            raise ValueError(
                f"{path}: the only supported run directive is '# run: offline'"
            )
        if group == "stubs":
            raise ValueError(f"{path}: local stubs have no runtime implementation")

    markers = [
        (index, match)
        for index, line in enumerate(lines)
        if (match := FIX.fullmatch(line))
    ]
    if len(markers) != 1:
        raise ValueError(f"{path}: exactly one '# fix:' or '# fix-json:' is required")
    index, marker = markers[0]
    if (
        index + 1 >= len(lines)
        or not lines[index + 1].strip()
        or lines[index + 1].lstrip().startswith("#")
    ):
        raise ValueError(
            f"{path}: the fix must immediately precede the invalid source line"
        )
    original = lines[index + 1]
    indent = original[: len(original) - len(original.lstrip())]
    mode, replacement = marker.groups()
    if mode == "fix-json":
        replacement = json.loads(replacement or "null")
        if not isinstance(replacement, str):
            raise ValueError(f"{path}: fix-json must contain a JSON string")
    if not replacement or not replacement.strip():
        raise ValueError(f"{path}: the repair must contain replacement source")
    adjusted = [indent + line if line else "" for line in replacement.splitlines()]
    if adjusted == [original]:
        raise ValueError(f"{path}: the repair must change the invalid source")
    return Case(
        path,
        Counter(codes),
        metadata.get("message", ""),
        dependencies,
        "\n".join(lines) + "\n",
        "\n".join(lines[:index] + adjusted + lines[index + 2 :]) + "\n",
        "run" in metadata,
    )


def error_diagnostics(output):
    errors = Counter()
    text = []
    headers = list(HEADERS.finditer(output))
    for index, header in enumerate(headers):
        end = headers[index + 1].start() if index + 1 < len(headers) else len(output)
        block = output[header.end() : end]
        block = re.split(r"(?m)^── |^Error:", block, maxsplit=1)[0]
        native, external = header.groups()
        if native and not re.search(r"(?m)^\s*× ", block):
            continue
        errors[native or f"ty::{external}"] += 1
        text.append(header.group())
        text.extend(line for line in block.splitlines() if not SOURCE_FRAME.match(line))
    return errors, " ".join(" ".join(text).split())


def project_env():
    env = os.environ.copy()
    for key in (
        "TYC_SKIP_CHECK",
        "TYC_NO_INTROSPECT",
        "VIRTUAL_ENV",
        "UV_PROJECT_ENVIRONMENT",
        "PYTHONPATH",
        "PYTHONHOME",
        "CLICOLOR_FORCE",
        "FORCE_COLOR",
        "MIETTE_GRAPHICAL",
    ):
        env.pop(key, None)
    env.update(NO_COLOR="1", TYC_NO_SYNC="1", PYTHONUTF8="1")
    return env


def dependency_environment(python, cases, env):
    if python is None:
        raise ValueError(
            "the installed tier requires --dependency-python from a virtual environment"
        )
    pins = {}
    for line in (
        (ROOT / "installed" / "requirements.txt")
        .read_text(encoding="utf-8")
        .splitlines()
    ):
        if line and not line.startswith("#"):
            name, version = line.split("==", 1)
            pins[name] = version
    names = sorted({package for case in cases for package in case.dependencies})
    unpinned = set(names) - pins.keys()
    if unpinned:
        raise ValueError(f"missing version pins for: {', '.join(sorted(unpinned))}")
    # Keep the venv entry point on Unix. Resolving its symlink would select
    # the system interpreter, whose prefix excludes the pinned packages.
    path = Path(python).absolute()
    probe = """
import importlib.metadata, json, sys
versions = {}
for package in sys.argv[1:]:
    try:
        versions[package] = importlib.metadata.version(package)
    except importlib.metadata.PackageNotFoundError:
        versions[package] = None
print(json.dumps([sys.prefix, list(sys.version_info[:2]), versions]))
"""
    result = subprocess.run(
        [path, "-I", "-c", probe, *names],
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=15,
        check=True,
    )
    prefix, version, installed = json.loads(result.stdout)
    if tuple(version) != (3, 13) or not (Path(prefix) / "pyvenv.cfg").is_file():
        raise ValueError(
            "--dependency-python must be a Python 3.13 virtual environment"
        )
    for name in names:
        if installed[name] != pins[name]:
            raise ValueError(
                f"{name}=={pins[name]} is required in {prefix} (found {installed[name]})"
            )
    return prefix


def run_case(case, compiler, prefix, timeout, python=sys.executable):
    env = project_env()
    if case.group == "installed":
        env["UV_PROJECT_ENVIRONMENT"] = prefix
    else:
        env["TYC_NO_INTROSPECT"] = "1"
    flags = ["--with-ty"] if case.group == "stdlib" else []
    manifest = MANIFEST + "".join(
        f'{json.dumps(package)} = "*"\n' for package in case.dependencies
    )
    commands = (("check", *flags), ("build", "--no-sync", *flags))
    try:
        with tempfile.TemporaryDirectory(prefix="tyc-negative-") as temp:
            project = Path(temp)
            (project / "typhon.toml").write_text(manifest, encoding="utf-8")
            if flags:
                (project / "pyproject.toml").write_text(
                    '[tool.ty.environment]\npython-version = "3.13"\n', encoding="utf-8"
                )
            src = project / "src"
            src.mkdir()
            support = ROOT / case.group / "_support"
            if support.is_dir():
                shutil.copytree(support, src, dirs_exist_ok=True)
            source = src / "main.ty"
            build_dir = project / "build"
            emitted = build_dir / "main.py"
            for name, body in (("invalid", case.invalid), ("repaired", case.repaired)):
                source.write_text(body, encoding="utf-8")
                for command in commands:
                    if build_dir.exists():
                        shutil.rmtree(build_dir)
                    proc = subprocess.run(
                        [compiler, *command],
                        cwd=project,
                        env=env,
                        capture_output=True,
                        text=True,
                        encoding="utf-8",
                        errors="replace",
                        timeout=timeout,
                    )
                    output = proc.stderr + "\n" + proc.stdout
                    label = f"{name} {' '.join(command)}"
                    # A missing signature can accompany a real type error.
                    # This diagnostic has no tyc:: code, so count it separately.
                    if re.search(
                        r"(?m)^error: declared dependenc(?:y|ies) could not be introspected:",
                        output,
                    ):
                        return f"{label}: dependency introspection failed\n{output}"
                    errors, descriptions = error_diagnostics(output)
                    if name == "invalid":
                        if proc.returncode != 1 or errors != case.expected:
                            return (
                                f"{label}: expected exit 1 and {dict(case.expected)}, "
                                f"got exit {proc.returncode} and {dict(errors)}\n{output}"
                            )
                        if (
                            case.message
                            and " ".join(case.message.split()) not in descriptions
                        ):
                            return f"{label}: missing diagnostic text {case.message!r}\n{output}"
                    elif proc.returncode != 0 or errors:
                        return f"{label}: expected exit 0 and no errors, got exit {proc.returncode}\n{output}"
                    elif command[0] == "build" and not emitted.is_file():
                        return f"{label}: no emitted build/main.py"
            # Compile every emitted module, including helpers the entry point
            # might never import. Only explicitly offline repairs execute.
            checks = [("byte-compile", ["-I", "-m", "compileall", "-q", "-f", "build"])]
            if case.run_offline:
                # Ignore inherited Python flags (especially PYTHONOPTIMIZE),
                # retaining build/ on sys.path for the generated runtime.
                checks.append(("run", ["-E", "-s", "-B", "build/main.py"]))
            for label, flags in checks:
                proc = subprocess.run(
                    [python, *flags],
                    cwd=project,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    timeout=timeout,
                )
                if proc.returncode:
                    return (
                        f"repaired {label}: expected exit 0, got {proc.returncode}\n"
                        f"{proc.stderr}\n{proc.stdout}"
                    )
    except subprocess.TimeoutExpired as exc:
        return f"{' '.join(exc.cmd[1:])} exceeded {timeout}s"
    except OSError as exc:
        return str(exc)
    return ""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("compiler", type=Path, help="path to the tyc executable")
    parser.add_argument("--tier", choices=TIERS, default="offline")
    parser.add_argument(
        "--dependency-python", help="Python 3.13 venv for the installed tier"
    )
    parser.add_argument("--filter", help="glob matched against the relative case path")
    parser.add_argument(
        "--jobs",
        type=int,
        default=min(os.cpu_count() or 1, 4),
        help="parallel workers for offline and stdlib cases",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=30,
        help="per compiler or Python invocation, in seconds",
    )
    args = parser.parse_args()
    if args.jobs < 1 or args.timeout <= 0:
        parser.error("--jobs and --timeout must be positive")
    compiler = args.compiler.resolve()
    if not compiler.is_file() or not os.access(compiler, os.X_OK):
        parser.error(f"not an executable compiler: {compiler}")
    cases = []
    prefix = None
    python = sys.executable
    try:
        for group in TIERS[args.tier]:
            paths = sorted(
                path
                for path in (ROOT / group).rglob("*.ty")
                if "_support" not in path.relative_to(ROOT).parts
            )
            if not paths and args.filter is None:
                raise ValueError(f"no fixtures in {group}")
            for path in paths:
                if args.filter is None or fnmatchcase(
                    path.relative_to(ROOT).as_posix(), args.filter
                ):
                    cases.append(read_case(path))
        if not cases:
            raise ValueError("no cases match the selection")
        if any(case.group == "stdlib" for case in cases) and not shutil.which("ty"):
            raise ValueError("the stdlib tier requires Astral ty on PATH")
        installed = [case for case in cases if case.group == "installed"]
        if installed:
            prefix = dependency_environment(
                args.dependency_python, installed, project_env()
            )
            python = str(Path(args.dependency_python).absolute())
        elif sys.version_info < (3, 13):
            python = shutil.which("python3.13")
            if not python:
                raise ValueError("byte-compiling repairs requires Python 3.13 or newer")
    except (ValueError, OSError, subprocess.SubprocessError) as exc:
        parser.error(str(exc))

    counts = Counter(case.group for case in cases)
    print(
        f"Checking {len(cases)} cases and repairs ({', '.join(f'{k}={v}' for k, v in counts.items())}), "
        f"including {sum(case.run_offline for case in cases)} offline executions",
        flush=True,
    )
    # Concurrent imports of large dependencies such as SQLAlchemy can
    # exhaust tyc's introspection deadline. Keep these probes serial and
    # preserve the strict error on every missing signature.
    parallel = [case for case in cases if case.group != "installed"]
    failed = 0
    for group, workers in ((parallel, args.jobs), (installed, 1)):
        with ThreadPoolExecutor(max_workers=workers) as pool:
            results = pool.map(
                lambda case: run_case(case, compiler, prefix, args.timeout, python),
                group,
            )
            for case, error in zip(group, results):
                if error:
                    print(f"FAIL {case.name}\n{error}", flush=True)
                    failed += 1
    print(f"{len(cases) - failed} passed, {failed} failed")
    return int(failed > 0)


if __name__ == "__main__":
    raise SystemExit(main())
