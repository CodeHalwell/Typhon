#!/usr/bin/env python3
"""Test the native installers and the packaged CLI offline, without changing PATH."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WINDOWS = os.name == "nt"
EXE = "tyc.exe" if WINDOWS else "tyc"
EXT = ".zip" if WINDOWS else ".tar.gz"
REPO = "CodeHalwell/Typhon"
GH_HELP = ["attestation", "verify", "--help"]


def require(ok, detail):
    if not ok:
        raise SystemExit(detail)


def mock_gh(args):
    """Record the installer's actual requests, including the archive it verified."""
    mode = os.environ["MOCK_PROVENANCE"]
    if args == GH_HELP:
        status = int(mode == "unavailable")
    elif args[:2] == ["attestation", "verify"]:
        archive = Path(args[2])
        args[2:3] = [archive.name, hashlib.sha256(archive.read_bytes()).hexdigest()]
        status = int(mode != "valid")
    elif args[:1] == ["api"]:
        print(1 if mode == "invalid" else 0)
        status = 0
    else:
        status = 2
    with (Path(os.environ["FIXTURES"]) / "gh.log").open("a") as calls:
        print(json.dumps(args), file=calls)
    return status


def check_provenance(work, mode, tag, archive):
    expected = [GH_HELP]
    if mode != "unavailable":
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        verify = ["attestation", "verify", archive.name, digest, "--repo", REPO]
        # The published beta.8 predates tag-bound builds. Exercise the new
        # policy on v99.0.0 fixtures even before the workspace version changes.
        if tag != "v1.0.0-beta.8":
            verify.extend(
                [
                    "--source-ref",
                    f"refs/tags/{tag}",
                    "--signer-workflow",
                    f"{REPO}/.github/workflows/release.yml",
                ]
            )
        expected.append(verify)
        if mode != "valid":
            expected.append(
                [
                    "api",
                    f"repos/{REPO}/attestations/sha256:{digest}",
                    "--jq",
                    ".attestations | length",
                ]
            )
    calls = [json.loads(line) for line in (work / "gh.log").read_text().splitlines()]
    require(calls == expected, f"Unexpected {mode} provenance checks: {calls!r}")


def run_installer(
    work, *, success, tag="", mode="unavailable", required=False, archive=None
):
    dest = work / "install dir"
    (work / "gh.log").write_text("")
    env = {
        **os.environ,
        "TYPHON_REQUIRE_ATTESTATION": str(int(required)),
        "TYPHON_VERSION": tag,
        "TYPHON_INSTALL_DIR": str(dest),
        "MOCK_PROVENANCE": mode,
        "MOCK_PYTHON": sys.executable,
        "MOCK_SCRIPT": str(Path(__file__).resolve()),
        "FIXTURES": str(work),
        "PATH": str(work) + os.pathsep + os.environ["PATH"],
    }
    if WINDOWS:
        env["INSTALL_SCRIPT"] = str(ROOT / "install.ps1")
        command = [
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            """
            $ErrorActionPreference = 'Stop'
            function Invoke-RestMethod {
                Get-Content -Raw (Join-Path $env:FIXTURES 'releases.json') | ConvertFrom-Json
            }
            function Invoke-WebRequest {
                param([uri]$Uri, $OutFile)
                Copy-Item (Join-Path $env:FIXTURES $Uri.Segments[-1]) $OutFile
            }
            function gh { & $env:MOCK_PYTHON $env:MOCK_SCRIPT --mock-gh @args }
            & $env:INSTALL_SCRIPT -NoPath
            """,
        ]
    else:
        for filename, script in {
            "curl": """case "$*" in
                *api.github.com*) cat "$FIXTURES/releases.json"; exit ;;
            esac
            while [ "$#" -gt 0 ]; do
                case "$1" in
                    -o) shift; output=$1 ;;
                    https:*) file=${1##*/} ;;
                esac
                shift
            done
            cp "$FIXTURES/$file" "$output"
            """,
            "gh": 'exec "$MOCK_PYTHON" "$MOCK_SCRIPT" --mock-gh "$@"',
        }.items():
            (work / filename).write_text("#!/bin/sh\nset -eu\n" + script + "\n")
            (work / filename).chmod(0o755)
        command = ["sh", ROOT / "install.sh"]
    proc = subprocess.run(command, env=env, cwd=work, capture_output=True, text=True)
    require((proc.returncode == 0) == success, proc.stdout + proc.stderr)
    if archive is not None:
        check_provenance(work, mode, tag, archive)
    require(not list(dest.glob(".tyc*")), "Installer left a staged executable")
    return dest / EXE


def smoke(work, target, dist):
    version = tomllib.loads((ROOT / "tyc/Cargo.toml").read_text())["workspace"][
        "package"
    ]["version"]
    name = f"tyc-{version}-{target}"
    archive = work / (name + EXT)
    shutil.copyfile(dist / archive.name, archive)
    manifest = work / "SHA256SUMS"
    checksum = (dist / (archive.name + ".sha256")).read_bytes()
    manifest.write_bytes(checksum)
    tag = "v" + version
    # Compact, reordered fields, a draft, a newer preview and historical v0 tags.
    candidates = [
        ("v2.0.0", True, False),
        ("v2.0.0-rc.1" if "-" not in tag else tag, False, True),
        (tag, False, "-" in tag),
        ("v0.12.0", False, False),
    ]
    (work / "releases.json").write_text(
        json.dumps(
            [
                dict(
                    url="https://example.invalid",
                    draft=draft,
                    tag_name=t,
                    prerelease=pre,
                )
                for t, draft, pre in candidates
            ],
            separators=(",", ":"),
        )
    )

    with zipfile.ZipFile(archive) if WINDOWS else tarfile.open(archive) as bundle:

        def read(filename):
            member = f"{name}/{filename}"
            return bundle.read(member) if WINDOWS else bundle.extractfile(member).read()

        license_text = read("LICENSE")
        require(license_text and read("LICENSE-ruff"), "Missing license")
        psf = read("LICENSE-CPython.txt")
        require(
            psf == (ROOT / "corpus/valid/LICENSE-CPython.txt").read_bytes()
            and b"PYTHON SOFTWARE FOUNDATION LICENSE VERSION 2" in psf
            and b"Python Software Foundation; All Rights Reserved" in psf,
            "Incomplete CPython license",
        )
        for adaptation in (
            b"datetime",
            b"random",
            b"reconstructs instances",
            b"math.fsum",
            b"list_sort.rs",
        ):
            require(
                adaptation in license_text,
                f"Missing CPython port summary for {adaptation!r}",
            )
        require(
            b"Tokio Contributors" in read("THIRD-PARTY-NOTICES.txt"),
            "Missing Tokio notice",
        )
        require(
            b"Rust Standard Library" in read("COPYRIGHT-library.html"),
            "Missing Rust notice",
        )

    installed = run_installer(work, success=True, archive=archive)
    previous = installed.read_bytes()
    for malformed in (
        checksum + checksum,
        b"0" * 64 + checksum[64:],
        checksum.replace(EXT.encode(), b".old"),
    ):
        manifest.write_bytes(malformed)
        run_installer(work, success=False)
        require(
            installed.read_bytes() == previous,
            "Failed checksum changed current installation",
        )

    # An incompatible binary and a working binary with a different version
    # must both be rejected, even with a correct hash and archive layout.
    for payload in (b"#!/bin/sh\nexit 37\n", previous):
        wrong_name = f"tyc-99.0.0-{target}"
        wrong = work / (wrong_name + EXT)
        if WINDOWS:
            with zipfile.ZipFile(wrong, "w") as output:
                output.writestr(f"{wrong_name}/{EXE}", payload)
        else:
            (work / EXE).write_bytes(payload)
            with tarfile.open(wrong, "w:gz") as output:
                output.add(work / EXE, f"{wrong_name}/{EXE}")
        digest = hashlib.sha256(wrong.read_bytes()).hexdigest()
        manifest.write_bytes(f"{digest}  {wrong.name}\n".encode())
        run_installer(
            work,
            success=False,
            tag="v99.0.0",
            mode="valid",
            required=True,
            archive=wrong,
        )
        require(
            installed.read_bytes() == previous,
            "Failed version check changed current installation",
        )

    manifest.write_bytes(checksum)
    # Use distinct bytes so replacing an old executable cannot masquerade
    # as a refused upgrade even when we only have one release binary.
    old = b"previous install"
    for mode, required, success in (
        ("unavailable", True, False),
        ("absent", True, False),
        ("invalid", True, False),
        ("invalid", False, False),
        ("absent", False, True),
        ("valid", True, True),
    ):
        installed.write_bytes(old)
        run_installer(
            work,
            success=success,
            tag=tag,
            mode=mode,
            required=required,
            archive=archive,
        )
        require(
            installed.read_bytes() == (previous if success else old),
            f"Unexpected installation after {mode} provenance (required={required})",
        )
    env = {**os.environ, "TYC_NO_SYNC": "1", "TYC_NO_INTROSPECT": "1"}
    subprocess.run([installed, "init", "hello"], check=True, cwd=work, env=env)

    def output(*args):
        return subprocess.check_output(args, cwd=work / "hello", env=env, text=True)

    output(installed, "check", "src")
    output(installed, "build", "--no-sync")
    actual = output(installed, "run")
    require("Hello from Typhon!" in actual, "Missing scaffold output")
    require(
        actual == output(sys.executable, "build/main.py"), "Scaffold output differs"
    )


if __name__ == "__main__":
    if sys.argv[1] == "--mock-gh":
        sys.exit(mock_gh(sys.argv[2:]))
    with tempfile.TemporaryDirectory() as temp:
        smoke(Path(temp), sys.argv[1], Path(sys.argv[2]).resolve())
    print("Release smoke test passed")
