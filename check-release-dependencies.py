#!/usr/bin/env python3
"""Verify the native dependency pins and audit Cargo.lock against RustSec."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent
NATIVE = Path("flatpak/gstreamer")


class Unavailable(Exception):
    pass


def setting(name, key):
    for line in (ROOT / NATIVE / name).read_text().splitlines():
        if line.startswith(key + "="):
            return line.split("=", 1)[1]
    raise ValueError(f"{NATIVE / name} does not set {key}")


def number(version):
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError(f"Unexpected GStreamer version {version!r}")
    return tuple(map(int, version.split(".")))


def check_overlay(minimum):
    """Return the GStreamer version that the app ships under /app."""
    version = setting("stage-overlay.sh", "version")
    archives = set(re.findall(r"  gst\S*-([\d.]+)\.tar", (ROOT / NATIVE / "sources.sha256").read_text()))
    if archives != {version}:
        raise ValueError(f"sources.sha256 pins GStreamer {sorted(archives)}, stage-overlay.sh builds {version}")
    if number(version) < number(minimum):
        raise ValueError(f"The pinned GStreamer {version} lacks security fixes from {minimum}")
    return version


def cargo_audit():
    if shutil.which("cargo-audit") is None:
        raise Unavailable("cargo-audit is missing. Install it with 'cargo install --locked cargo-audit'")
    # cargo-audit also obeys an audit.toml in the Cargo home, which can hide a
    # vulnerability or keep an old database. Give it an empty one.
    # The yanked check would look up every crate name online. Without it the
    # only request is for the public advisory database.
    database = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo") / "advisory-db"
    command = ["cargo-audit", "audit", "--json", "--no-yanked", "--file", ROOT / "Cargo.lock",
               "--db", database.absolute()]
    with tempfile.TemporaryDirectory() as empty:
        try:
            result = subprocess.run(command, cwd=empty, env=dict(os.environ, CARGO_HOME=empty),
                                    capture_output=True, text=True, timeout=300)
            found = json.loads(result.stdout)
            vulnerable = found["vulnerabilities"]["list"]
        except (subprocess.TimeoutExpired, ValueError, KeyError) as error:
            detail = str(error) if isinstance(error, subprocess.TimeoutExpired) else result.stderr.strip()
            raise Unavailable(f"cargo-audit could not finish. {detail}") from None
    if result.returncode and not vulnerable:
        raise Unavailable(f"cargo-audit exited with status {result.returncode}. {result.stderr.strip()}")
    # It names the commit only after a fetch.
    if not found["database"].get("last-commit"):
        raise Unavailable("cargo-audit did not fetch the advisory database")
    return found


def main():
    version = check_overlay(setting("security.env", "gstreamer_minimum"))
    print(f"Pinned GStreamer {version}")
    found = cargo_audit()
    for kind, items in found["warnings"].items():
        for item in items:
            if item.get("advisory"):
                print(f"Warning: {kind} {item['package']['name']} {item['advisory']['id']}")
    rejected = found["vulnerabilities"]["list"]
    for item in rejected:
        print(f"{item['advisory']['id']} {item['package']['name']}: {item['advisory']['title']}")
    if rejected:
        raise ValueError("vulnerable crates in Cargo.lock")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, Unavailable) as error:
        sys.exit(f"Dependency check failed: {error}")
