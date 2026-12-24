#!/usr/bin/env python3
"""Build a single release archive from the locked tyc binary on its native runner."""

import argparse
import gzip
import hashlib
import shutil
import tarfile
import tempfile
import tomllib
import zipfile
from pathlib import Path

from release_notices import ROOT, collect


def package(target, binary, destination):
    version = tomllib.loads((ROOT / "tyc/Cargo.toml").read_text())["workspace"][
        "package"
    ]["version"]
    name = f"tyc-{version}-{target}"
    windows = "windows" in target
    executable = "tyc.exe" if windows else "tyc"
    destination.mkdir(exist_ok=True, parents=True)
    archive = destination / (name + (".zip" if windows else ".tar.gz"))
    with tempfile.TemporaryDirectory() as temp:
        stage = Path(temp) / name
        collect(target, stage)
        shutil.copyfile(binary, stage / executable)
        shutil.copyfile(ROOT / "LICENSE", stage / "LICENSE")
        shutil.copyfile(ROOT / "tyc/vendor/LICENSE", stage / "LICENSE-ruff")
        shutil.copyfile(
            ROOT / "corpus/valid/LICENSE-CPython.txt", stage / "LICENSE-CPython.txt"
        )
        shutil.copyfile(ROOT / "README.md", stage / "README.md")
        if windows:
            with zipfile.ZipFile(archive, "w") as output:
                for path in sorted(stage.iterdir()):
                    # A retry packaging identical input should generate the
                    # same bytes so an upload can resume on a partial draft.
                    entry = zipfile.ZipInfo(f"{name}/{path.name}")
                    entry.compress_type = zipfile.ZIP_DEFLATED
                    output.writestr(entry, path.read_bytes())
        else:
            with (
                gzip.GzipFile(archive, "wb", mtime=0) as compressed,
                tarfile.open(fileobj=compressed, mode="w") as output,
            ):
                for path in sorted(stage.iterdir()):
                    info = output.gettarinfo(str(path), f"{name}/{path.name}")
                    info.mode = 0o755 if path.name == executable else 0o644
                    info.uid = info.gid = info.mtime = 0
                    info.uname = info.gname = ""
                    with path.open("rb") as source:
                        output.addfile(info, source)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (destination / (archive.name + ".sha256")).write_bytes(
        f"{digest}  {archive.name}\n".encode()
    )
    print(archive)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target")
    parser.add_argument("binary", type=Path)
    parser.add_argument("destination", type=Path)
    options = parser.parse_args()
    package(options.target, options.binary, options.destination)
