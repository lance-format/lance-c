#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: Copyright The Lance Authors

"""Validate the version and the stable Lance dependency source before packaging."""

import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"


def is_lance_crate(name):
    return name in {"lance", "fsst"} or (name.startswith("lance-") and name != "lance-c")


def verify_stable_lance(manifest, packages):
    core = manifest["dependencies"]["lance"]
    pin = core if isinstance(core, str) else core.get("version", "")
    if not re.fullmatch(r"=\d+\.\d+\.\d+", pin):
        raise SystemExit("Release builds require an exact stable Lance version from crates.io")

    for section in ("dependencies", "dev-dependencies", "build-dependencies"):
        for name, spec in manifest.get(section, {}).items():
            if not is_lance_crate(name):
                continue
            if isinstance(spec, str):
                spec = {"version": spec}
            if spec.get("version") != pin or any(key in spec for key in ("git", "path", "registry")):
                raise SystemExit(f"{section}.{name} must use crates.io {pin}")

    for package in packages:
        name = package["name"]
        if not is_lance_crate(name):
            continue
        if package.get("source") != CRATES_IO or not re.fullmatch(r"[0-9a-f]{64}", package.get("checksum", "")):
            raise SystemExit(f"{name} must be locked to a checksummed crates.io package")
        # The REST client has its own version line and is published separately.
        if name != "lance-namespace-reqwest-client" and package["version"] != pin[1:]:
            raise SystemExit(f"{name} must be locked to Lance {pin[1:]}")


def main():
    manifest = tomllib.loads(Path("Cargo.toml").read_text())
    packages = tomllib.loads(Path("Cargo.lock").read_text())["package"]
    version = manifest["package"]["version"]
    expected = os.environ.get("EXPECTED_VERSION")
    if expected and expected != version:
        raise SystemExit(f"Expected lance-c {expected}, but Cargo.toml specifies {version}")
    if os.environ.get("GITHUB_REF_TYPE") == "tag" and os.environ["GITHUB_REF_NAME"] != f"v{version}":
        raise SystemExit(f"Release tag must be v{version}")
    if not any(package["name"] == "lance-c" and package["version"] == version for package in packages):
        raise SystemExit(f"Cargo.lock must record lance-c {version}")
    subprocess.run([sys.executable, ".github/scripts/sync-version-header.py", "--check"], check=True)
    verify_stable_lance(manifest, packages)
    if output := os.environ.get("GITHUB_OUTPUT"):
        with Path(output).open("a") as stream:
            stream.write(f"version={version}\n")


if __name__ == "__main__":
    main()
