#!/usr/bin/env python3
"""Check that the packaging definitions agree with each other.

Usage: python3 -I tools/check-packaging-consistency.py [REPOSITORY_ROOT]

The Flatpak manifest's finish-args and command must equal the one live
flatpak build-finish call in build-flatpak-bundle.sh. Comment-only lines are
ignored, and a script with no live call or more than one is an error. The
Cargo.toml and Cargo.lock versions must equal the first (top) AppStream
release. The application ID must agree in the manifest, metainfo id and
launchable, desktop entry, D-Bus service, GSettings schema, bundle script and
src/app_info.rs. Desktop and service commands must start with the manifest command.
The manifest's runtime-version must equal runtime_branch in
flatpak/gstreamer/runtime.env, and no tracked shell or Python script may name
an org.gnome.Platform or org.gnome.Sdk branch directly.
"""

import configparser
import json
from pathlib import Path
import re
import shlex
import sys
import tomllib
import xml.etree.ElementTree as ET

APP_ID = "io.github.filipboive.ChromaPattern"


def live_lines(text):
    """Return the lines of a shell script that are not comment-only."""
    return [line for line in text.splitlines() if not line.lstrip().startswith("#")]


def live_text(text):
    """Return the live lines joined, with backslash continuations folded."""
    return re.sub(r"\\\n", " ", "\n".join(live_lines(text)))


def live_build_finish_call(script_text):
    calls = re.findall(r"flatpak build-finish([^\n]*)", live_text(script_text))
    if len(calls) != 1:
        raise ValueError(f"expected exactly one live flatpak build-finish call, found {len(calls)}")
    return calls[0]


def bundle_finish_arguments(script_text):
    """Return (finish-args, command) from the live flatpak build-finish call."""
    command = None
    finish_args = []
    for token in shlex.split(live_build_finish_call(script_text)):
        if token.startswith("--command="):
            command = token.removeprefix("--command=")
        elif token.startswith("--"):
            finish_args.append(token)
    return finish_args, command


def app_id_arguments(script_text):
    """Return (flatpak subcommand, tokens) for each live build-init and build-bundle call."""
    found = []
    for line in live_text(script_text).splitlines():
        match = re.search(r"flatpak (build-init|build-bundle)(.*)", line)
        if match:
            found.append((match[1], shlex.split(match[2])))
    return found


def first_token(value):
    return shlex.split(value)[0] if value.strip() else ""


def check(root):
    errors = []
    manifest = json.loads((root / "flatpak" / f"{APP_ID}.json").read_text())
    app_id = manifest.get("id")
    command = manifest.get("command")
    data = root / "data"
    script_text = (root / "build-flatpak-bundle.sh").read_text()

    script_args, script_command = bundle_finish_arguments(script_text)
    manifest_args = manifest.get("finish-args", [])
    if sorted(script_args) != sorted(manifest_args):
        errors.append(
            "finish-args differ: manifest has "
            f"{sorted(manifest_args)}, build-flatpak-bundle.sh has {sorted(script_args)}"
        )
    if script_command != command:
        errors.append(
            f"command differs: manifest {command!r}, build-flatpak-bundle.sh {script_command!r}"
        )

    cargo_version = tomllib.loads((root / "Cargo.toml").read_text())["package"]["version"]
    lock = tomllib.loads((root / "Cargo.lock").read_text())
    lock_versions = [p["version"] for p in lock["package"] if p["name"] == "showtime-rust"]
    if lock_versions != [cargo_version]:
        errors.append(f"Cargo.lock showtime-rust versions {lock_versions} differ from Cargo.toml {cargo_version}")

    metainfo_root = ET.parse(data / f"{APP_ID}.metainfo.xml").getroot()
    release = metainfo_root.find("releases/release")
    release_version = release.get("version") if release is not None else None
    if release_version != cargo_version:
        errors.append(
            f"first (top) AppStream release is {release_version!r}, Cargo.toml version is {cargo_version!r}"
        )
    if metainfo_root.findtext("id") != app_id:
        errors.append(f"metainfo <id> is {metainfo_root.findtext('id')!r}, manifest id is {app_id!r}")
    launchables = [item.text for item in metainfo_root.findall("launchable") if item.get("type") == "desktop-id"]
    if launchables != [f"{app_id}.desktop"]:
        errors.append(f"metainfo desktop-id launchable is {launchables!r}, expected {[app_id + '.desktop']!r}")

    desktop = configparser.ConfigParser(interpolation=None, strict=False)
    desktop.optionxform = str
    desktop.read_string((data / f"{APP_ID}.desktop").read_text())
    if desktop.get("Desktop Entry", "Icon", fallback=None) != app_id:
        errors.append(f"desktop Icon is {desktop.get('Desktop Entry', 'Icon', fallback=None)!r}, expected {app_id!r}")
    for section in desktop.sections():
        if desktop.has_option(section, "Exec"):
            if first_token(desktop.get(section, "Exec")) != command:
                errors.append(f"desktop [{section}] Exec does not start with {command!r}")

    service = configparser.ConfigParser(interpolation=None, strict=False)
    service.optionxform = str
    service.read_string((data / f"{APP_ID}.service").read_text())
    if service.get("D-BUS Service", "Name", fallback=None) != app_id:
        errors.append(f"D-Bus service Name is {service.get('D-BUS Service', 'Name', fallback=None)!r}, expected {app_id!r}")
    if first_token(service.get("D-BUS Service", "Exec", fallback="")) != command:
        errors.append(f"D-Bus service Exec does not start with {command!r}")

    schema_root = ET.parse(data / f"{APP_ID}.gschema.xml").getroot()
    schema_path = "/" + app_id.replace(".", "/") + "/"
    schemas = schema_root.findall("schema")
    if not schemas:
        errors.append("GSettings schema file has no schema")
    for schema in schemas:
        if not schema.get("id", "").startswith(app_id + "."):
            errors.append(f"GSettings schema id {schema.get('id')!r} is not under {app_id!r}")
        if not schema.get("path", "").startswith(schema_path):
            errors.append(f"GSettings schema path {schema.get('path')!r} is not under {schema_path!r}")
    for enum in schema_root.findall("enum"):
        if not enum.get("id", "").startswith(app_id + "."):
            errors.append(f"GSettings enum id {enum.get('id')!r} is not under {app_id!r}")

    info_text = (root / "src" / "app_info.rs").read_text()
    match = re.search(r'const APP_ID: &str = "([^"]+)";', info_text)
    if match is None or match[1] != app_id:
        errors.append(f"src/app_info.rs APP_ID is {match[1] if match else None!r}, expected {app_id!r}")

    for kind, tokens in app_id_arguments(script_text):
        if app_id not in tokens:
            errors.append(f"build-flatpak-bundle.sh {kind} call does not name {app_id!r}")
    runtime_env = (root / "flatpak" / "gstreamer" / "runtime.env").read_text()
    branches = re.findall(r"^runtime_branch=(\S+)$", runtime_env, re.MULTILINE)
    if len(branches) != 1:
        errors.append(f"flatpak/gstreamer/runtime.env must set runtime_branch exactly once, found {branches!r}")
    elif manifest.get("runtime-version") != branches[0]:
        errors.append(
            f"manifest runtime-version is {manifest.get('runtime-version')!r}, runtime.env runtime_branch is {branches[0]!r}"
        )
    hard_coded = re.compile(r"org\.gnome\.(?:Platform|Sdk)//(?!\$)[\w.-]+|org\.gnome\.Platform\s+(?:master|\d+)\b")
    for script in sorted(list(root.glob("*.sh")) + list(root.glob("*.py"))
                         + list((root / "tools").glob("*")) + list((root / "flatpak").rglob("*.sh"))):
        if script.is_file() and script.suffix in (".sh", ".py"):
            for number, line in enumerate(script.read_text().splitlines(), 1):
                if not line.lstrip().startswith("#") and hard_coded.search(line):
                    errors.append(f"{script.relative_to(root)}:{number} names a runtime branch; read runtime_branch from runtime.env")
    native = root / "flatpak" / "gstreamer"
    applied = re.findall(r"^apply_patch \S+ (\S+\.patch)$", (native / "stage-overlay.sh").read_text(), re.MULTILINE)
    if len(set(applied)) != len(applied):
        errors.append("stage-overlay.sh applies a patch more than once")
    if set(applied) != {path.name for path in native.glob("*.patch")}:
        errors.append("flatpak/gstreamer holds a patch that stage-overlay.sh does not apply, or the other way round")
    for name in ("desktop", "service", "gschema.xml", "metainfo.xml"):
        if not (data / f"{APP_ID}.{name}").is_file():
            errors.append(f"missing data/{APP_ID}.{name}")
    return errors


def main(argv):
    if len(argv) > 2:
        print("Usage: python3 -I tools/check-packaging-consistency.py [REPOSITORY_ROOT]", file=sys.stderr)
        return 2
    root = Path(argv[1]) if len(argv) == 2 else Path(__file__).resolve().parent.parent
    try:
        errors = check(root)
    except (ValueError, KeyError, OSError, configparser.Error, ET.ParseError, tomllib.TOMLDecodeError) as error:
        print(f"packaging consistency: {error}", file=sys.stderr)
        return 1
    for error in errors:
        print(f"packaging consistency: {error}", file=sys.stderr)
    if not errors:
        print("packaging consistency: ok")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
