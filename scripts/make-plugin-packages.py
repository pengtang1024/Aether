#!/usr/bin/env python3
"""Merge staged plugin packages, sign them, and emit flat tar.gz archives.

The daemon reads a single update.json for every platform, so a plugin update
must be a fat package holding the binaries for all platforms. The three
build jobs stage one platform each under build/plugins/<id>/; the publish
job downloads them all into one artifacts/ directory (merge-multiple), so
this script merges the per-id directories, validates that every platform's
executable is present, signs the merged plugin.json with the offline release
key, and writes aether-plugin-<id>-<version>.tar.gz flat into artifacts/.

Signing MUST run on the merged directory before tarring: aether-plugin-sign
records a hash of every file except plugin.json, so signing an incomplete
package (or signing after the archive is built) yields a broken update.

Without AETHER_UPDATE_SECRET_KEY no unsigned packages are produced, and the
staged plugin directories are removed so they cannot break sha256sum * or
leave orphan assets in the release.
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

DEFAULT_SIGN_CMD = (
    "cargo run --quiet -p aether-update --bin aether-plugin-sign --"
)

# Every first-party plugin declares all five platform keys in its
# plugin.json `executable` map. A package missing any one of them would
# leave that platform unable to update, so fail the whole release.
REQUIRED_PLATFORMS = (
    "linux-x86_64",
    "linux-aarch64",
    "windows-x86_64",
    "windows-arm64",
    "macos-universal",
)


def find_staged_plugins(roots: list[Path]) -> dict[str, list[Path]]:
    """Map plugin id -> every staged directory holding a package for it.

    The publish job downloads all platform artifacts into one folder with
    merge-multiple, so staged <id>/ directories may land at the artifacts
    root or be nested (e.g. build/plugins/<id>/) depending on how the upload
    action computed its least-common-ancestor. Search recursively and group
    by the id in plugin.json so every platform variant is merged into one
    fat package regardless of the exact layout.
    """
    found: dict[str, list[Path]] = {}
    seen: set[Path] = set()
    for root in roots:
        if not root.is_dir():
            raise SystemExit(f"stage directory does not exist: {root}")
        for manifest in sorted(root.rglob("plugin.json")):
            directory = manifest.parent.resolve()
            if directory in seen:
                continue
            seen.add(directory)
            try:
                data = json.loads(manifest.read_text(encoding="utf-8"))
            except (OSError, ValueError) as error:
                raise SystemExit(f"{manifest}: invalid plugin.json: {error}") from error
            plugin_id = data.get("id")
            if not isinstance(plugin_id, str) or not plugin_id:
                raise SystemExit(f"{manifest}: plugin.json has no id")
            found.setdefault(plugin_id, []).append(directory)
    return dict(sorted(found.items()))


def merge_and_validate(plugin_id: str, sources: list[Path], dest: Path) -> str:
    """Copy all staged variants of one plugin into dest; return its version."""
    version: str | None = None
    for source in sources:
        manifest = json.loads((source / "plugin.json").read_text(encoding="utf-8"))
        source_version = manifest.get("version")
        if not isinstance(source_version, str) or not source_version:
            raise SystemExit(f"{source / 'plugin.json'}: no version")
        if version is None:
            version = source_version
        elif version != source_version:
            raise SystemExit(
                f"plugin {plugin_id}: version mismatch across platforms "
                f"({version} vs {source_version})"
            )
        for item in source.rglob("*"):
            relative = item.relative_to(source)
            target = dest / relative
            if item.is_dir():
                target.mkdir(parents=True, exist_ok=True)
            elif item.is_file():
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(item, target)

    merged_manifest = json.loads((dest / "plugin.json").read_text(encoding="utf-8"))
    executables = merged_manifest.get("executable", {})
    if not isinstance(executables, dict):
        raise SystemExit(f"plugin {plugin_id}: executable is not an object")
    missing_keys = [key for key in REQUIRED_PLATFORMS if key not in executables]
    if missing_keys:
        raise SystemExit(
            f"plugin {plugin_id}: missing platform executable entries: "
            + ", ".join(missing_keys)
        )
    missing_files = []
    for key in REQUIRED_PLATFORMS:
        relative = executables[key]
        if not isinstance(relative, str) or not (dest / relative).is_file():
            missing_files.append(f"{key} -> {relative}")
    if missing_files:
        raise SystemExit(
            f"plugin {plugin_id}: missing executable files: " + ", ".join(missing_files)
        )
    return version


def sign_package(package: Path, sign_cmd: str) -> None:
    command = shlex.split(sign_cmd) + [str(package)]
    print(f"  signing {package.name}")
    subprocess.run(command, check=True)


def tar_package(package: Path, version: str, out_dir: Path) -> Path:
    archive = out_dir / f"aether-plugin-{package.name}-{version}.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        for item in sorted(package.rglob("*")):
            if item.is_file():
                tar.add(item, arcname=str(item.relative_to(package)))
    return archive


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--artifacts-dir", default="artifacts")
    parser.add_argument(
        "--stage-dir",
        action="append",
        default=[],
        help="stage root containing <id>/plugin.json (repeatable; defaults to artifacts-dir)",
    )
    parser.add_argument("--sign-cmd", default=DEFAULT_SIGN_CMD)
    args = parser.parse_args()

    artifacts_dir = Path(args.artifacts_dir).resolve()
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    roots = [Path(path).resolve() for path in args.stage_dir] or [artifacts_dir]

    sources_by_id = find_staged_plugins(roots)
    staged_dirs = {
        directory for sources in sources_by_id.values() for directory in sources
    }

    def remove_stage_directories() -> None:
        # Release assets must be flat: sha256sum * (next step) is non-recursive
        # and fails on directories, and release files must be plain files.
        # Remove every downloaded stage directory (including empty wrappers
        # such as build/plugins/ left by the artifact download layout).
        for child in sorted(artifacts_dir.iterdir()):
            if child.is_dir():
                shutil.rmtree(child, ignore_errors=True)
        for directory in sorted(staged_dirs):
            if directory.exists() and not directory.is_relative_to(artifacts_dir):
                shutil.rmtree(directory, ignore_errors=True)

    if not sources_by_id:
        remove_stage_directories()
        print("no staged plugins found; nothing to package")
        return 0

    secret = os.environ.get("AETHER_UPDATE_SECRET_KEY", "").strip()
    if not secret:
        print(
            "::warning::AETHER_UPDATE_SECRET_KEY is not configured; "
            "skipping unsigned plugin packages"
        )
        remove_stage_directories()
        return 0

    produced: list[Path] = []
    with tempfile.TemporaryDirectory(prefix="aether-plugin-pkgs-") as temp:
        staging = Path(temp)
        for plugin_id, sources in sources_by_id.items():
            package = staging / plugin_id
            package.mkdir(parents=True)
            version = merge_and_validate(plugin_id, sources, package)
            sign_package(package, args.sign_cmd)
            archive = tar_package(package, version, artifacts_dir)
            produced.append(archive)
            print(f"  {plugin_id}: {archive.name} ({archive.stat().st_size} bytes)")

    remove_stage_directories()

    print(f"produced {len(produced)} signed plugin package(s) in {artifacts_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
