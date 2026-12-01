#!/usr/bin/env python3
"""Stage first-party plugin packages for a release build.

Layout:
  build/plugins/<id>/plugin.json
  build/plugins/<id>/bin/<platform-binary>

The manifest's executable path is kept as-is, so the Host can resolve it
relative to the plugin package root.
"""

from __future__ import annotations

import argparse
import json
import platform
import shutil
import subprocess
import sys
from pathlib import Path

# (manifest path, built binary name)
PLUGINS = [
    ("crates/aether-plugin-http/plugin.json", "aether-plugin-http"),
    ("crates/aether-plugin-ftp/plugin.json", "aether-plugin-ftp"),
    ("crates/aether-plugin-media/plugin.json", "aether-plugin-media"),
    ("crates/aether-plugin-bt/plugin.json", "aether-plugin-bt"),
    ("crates/aether-plugin-webdav/plugin.json", "aether-plugin-webdav"),
    ("crates/aether-plugin-s3/plugin.json", "aether-plugin-s3"),
    ("crates/aether-plugin-sftp/plugin.json", "aether-plugin-sftp"),
    ("crates/aether-plugin-extractor/plugin.json", "aether-plugin-extractor"),
    ("crates/aether-plugin-thunder/plugin.json", "aether-plugin-thunder"),
    ("crates/aether-plugin-ipfs/plugin.json", "aether-plugin-ipfs"),
    ("crates/aether-plugin-rtmp/plugin.json", "aether-plugin-rtmp"),
    ("crates/aether-plugin-aria2/plugin.json", "aether-plugin-aria2"),
    ("crates/aether-plugin-cloud/plugins/gdrive/plugin.json", "aether-plugin-gdrive"),
    ("crates/aether-plugin-cloud/plugins/onedrive/plugin.json", "aether-plugin-onedrive"),
    ("crates/aether-plugin-cloud/plugins/dropbox/plugin.json", "aether-plugin-dropbox"),
    ("crates/aether-plugin-baidupan/plugin.json", "aether-plugin-baidupan"),
    ("crates/aether-plugin-aliyunpan/plugin.json", "aether-plugin-aliyunpan"),
]


# Manifest keys from `aether_plugin_sdk::current_platform_key()`. Everything
# else must fail loudly: guessing `linux-x86_64` for an unknown architecture
# stages a package the SDK resolves to `unknown`, so it can never be installed.
PLATFORM_KEYS = {
    "linux": {
        "x86_64": "linux-x86_64",
        "aarch64": "linux-aarch64",
    },
    "windows": {
        "amd64": "windows-x86_64",
        "x86_64": "windows-x86_64",
        "arm64": "windows-arm64",
        "aarch64": "windows-arm64",
    },
}


def platform_key() -> str:
    system = platform.system().lower()
    machine = platform.machine().lower()
    if system == "darwin":
        return "macos-universal"
    keys = PLATFORM_KEYS.get(system)
    if keys is None:
        raise SystemExit(f"unsupported platform: {system}/{machine}")
    try:
        return keys[machine]
    except KeyError:
        supported = ", ".join(sorted(keys))
        raise SystemExit(
            f"unsupported {system} architecture: {machine} (supported: {supported})"
        )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--target-dir", default="target/release")
    parser.add_argument("--out", default="build/plugins")
    parser.add_argument("--platform-key")
    # Universal macOS builds: lipo each plugin from this second arch dir.
    parser.add_argument("--merge-target-dir")
    args = parser.parse_args()

    root = Path(__file__).resolve().parent.parent
    target_dir = (root / args.target_dir).resolve()
    out = (root / args.out).resolve()
    key = args.platform_key or platform_key()
    suffix = ".exe" if key.startswith("windows-") else ""
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)

    # media and rtmp shell out to ffmpeg. Linux packages ship a minimal
    # build inside each package; other platforms keep using PATH.
    ffmpeg_dir = root / "build" / "ffmpeg"
    subprocess.run(
        [
            sys.executable,
            str(root / "scripts" / "build-ffmpeg.py"),
            "--platform-key",
            key,
            "--out",
            str(ffmpeg_dir),
        ],
        check=True,
    )
    ffmpeg = ffmpeg_dir / key / "ffmpeg"

    staged = 0
    for manifest_rel, binary_name in PLUGINS:
        manifest_path = root / manifest_rel
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        relative = manifest.get("executable", {}).get(key)
        if not relative:
            raise SystemExit(f"{manifest_rel}: no executable for {key}")
        source = target_dir / f"{binary_name}{suffix}"
        if not source.is_file():
            raise SystemExit(f"missing built plugin binary: {source}")
        package = out / manifest["id"]
        destination = package / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        if args.merge_target_dir and key == "macos-universal":
            second = (root / args.merge_target_dir).resolve() / f"{binary_name}{suffix}"
            if not second.is_file():
                raise SystemExit(f"missing second-arch plugin binary: {second}")
            subprocess.run(
                ["lipo", "-create", str(source), str(second), "-output", str(destination)],
                check=True,
            )
        else:
            shutil.copy2(source, destination)
        destination.chmod(0o755)
        shutil.copy2(manifest_path, package / "plugin.json")
        # Plugin updates are distributed as standalone packages too. Ship the
        # same MIT + third-party licence bundle the app uses so a separately
        # updated plugin is never missing its notices.
        shutil.copy2(root / "LICENSE", package / "LICENSE")
        shutil.copy2(root / "THIRD_PARTY_NOTICES.md", package / "THIRD_PARTY_NOTICES.md")
        shutil.copy2(root / "THIRD_PARTY_LICENSES.md", package / "THIRD_PARTY_LICENSES.md")
        shutil.copytree(root / "LICENSES", package / "LICENSES")
        if manifest["id"] in ("media", "rtmp") and ffmpeg.is_file():
            shutil.copy2(ffmpeg, destination.parent / ffmpeg.name)
            (destination.parent / ffmpeg.name).chmod(0o755)
        staged += 1

    print(f"staged {staged} plugins for {key} in {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
