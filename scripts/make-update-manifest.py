#!/usr/bin/env python3
"""Generate an update.json manifest from release artifacts.

Usage:
    scripts/make-update-manifest.py --dist dist --version 0.3.0 \
        [--out dist/update.json] [--channel stable] [--rollout 100] \
        [--base-url https://github.com/<owner>/<repo>/releases/download/v0.3.0] \
        [--notes-url https://github.com/<owner>/<repo>/releases/tag/v0.3.0] \
        [--plugins-dir artifacts]

With --plugins-dir, every `*.tar.gz` in that directory is treated as a
signed plugin update package: its `id` and `version` are read from the
`plugin.json` at the archive root (never from the file name), and it is
emitted in the manifest's `plugins` map. The daemon uses a single update URL
for all platforms, so each plugin package is a fat archive holding the
binaries for every platform.

Platform keys match aether_plugin_sdk::current_platform_key(). One asset per
key: when a platform ships both a .deb and an AppImage, the AppImage wins
(the updater can swap it in place). The installer package the platform also
ships goes into `packages`, so a distro install can download the .deb and ask
the user to run dpkg. Windows setup .exe files are release assets but not
manifest entries — the portable zip covers that platform key.

Linux releases also carry the bare programs (`aether-<version>-linux-<arch>`,
`aether-daemon-...`) that a package install updates into user space: they land
in the manifest's `runtimes` map, which the launcher re-verifies on every
start.

The manifest is only trustworthy once signed (aether-update-sign); the
release workflow drops it when no signing key is configured.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import tarfile
from datetime import datetime, timezone
from pathlib import Path

DEFAULT_BASE = "https://github.com/pengtang1024/Aether/releases/download/v{version}"
DEFAULT_NOTES = "https://github.com/pengtang1024/Aether/releases/tag/v{version}"

# (pattern, platform key, kind). First match wins: AppImage leads the .deb
# for the same key because the updater can swap it in place.
# Higher rank wins for the same platform key.
KIND_RANK = {"deb": 0, "zip": 0, "dmg": 0, "appimage": 1}

PATTERNS = [
    (re.compile(r"^aether-(?P<version>[^_]+)-linux-x86_64\.AppImage$"), "linux-x86_64", "appimage"),
    (re.compile(r"^aether-(?P<version>[^_]+)-linux-aarch64\.AppImage$"), "linux-aarch64", "appimage"),
    (re.compile(r"^aether_(?P<version>[^_]+)_amd64\.deb$"), "linux-x86_64", "deb"),
    (re.compile(r"^aether_(?P<version>[^_]+)_arm64\.deb$"), "linux-aarch64", "deb"),
    (re.compile(r"^aether-(?P<version>[^_]+)-windows-x86_64\.zip$"), "windows-x86_64", "zip"),
    (re.compile(r"^aether-(?P<version>[^_]+)-windows-arm64\.zip$"), "windows-arm64", "zip"),
    (re.compile(r"^aether-(?P<version>[^_]+)-macos-universal\.dmg$"), "macos-universal", "dmg"),
]

# Bare programs a package install can swap into user space. The launcher
# verifies each one against the signed manifest before starting it, so these
# are what makes post-install updates silent (no root, no prompt).
RUNTIME_PATTERNS = [
    (
        re.compile(r"^(?P<program>aether(?:-[a-z-]+)?)-(?P<version>[^_]+)-linux-(?P<arch>x86_64|aarch64)$"),
        "linux-{arch}",
    ),
]


def digest(path: Path) -> tuple[str, int]:
    hasher = hashlib.sha256()
    size = 0
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            hasher.update(chunk)
            size += len(chunk)
    return hasher.hexdigest(), size


def match_runtime(name: str, version: str) -> tuple[str, str] | None:
    """Platform key and program name for a bare Linux program, if `name` is one."""
    for pattern, key_template in RUNTIME_PATTERNS:
        match = pattern.match(name)
        if not match:
            continue
        found = match.group("version")
        if found != version:
            print(
                f"{name}: version {found} does not match --version {version}",
                file=sys.stderr,
            )
            return None
        return key_template.format(arch=match.group("arch")), match.group("program")
    return None


def scan_plugins(plugins_dir: Path, base: str) -> dict[str, dict]:
    """Read plugin id/version from each tar.gz's root plugin.json.

    A malformed archive or a missing/invalid manifest is a hard error: a
    partial plugin map would silently leave some plugins unable to update.
    """
    plugins: dict[str, dict] = {}
    for path in sorted(plugins_dir.glob("*.tar.gz")):
        try:
            with tarfile.open(path, "r:gz") as archive:
                members = archive.getmembers()
                member = next(
                    (m for m in members if m.name.lstrip("./") == "plugin.json"),
                    None,
                )
                if member is None or not member.isfile():
                    raise ValueError("missing plugin.json at archive root")
                handle = archive.extractfile(member)
                if handle is None:
                    raise ValueError("cannot read plugin.json from archive")
                manifest = json.loads(handle.read().decode("utf-8"))
        except (tarfile.TarError, OSError, ValueError, UnicodeDecodeError) as error:
            print(f"{path.name}: invalid plugin package: {error}", file=sys.stderr)
            raise SystemExit(1) from error

        plugin_id = manifest.get("id")
        version = manifest.get("version")
        if not isinstance(plugin_id, str) or not plugin_id:
            print(f"{path.name}: plugin.json has no id", file=sys.stderr)
            raise SystemExit(1)
        if not isinstance(version, str) or not version:
            print(f"{path.name}: plugin.json has no version", file=sys.stderr)
            raise SystemExit(1)
        if plugin_id in plugins:
            print(f"{path.name}: duplicate plugin id {plugin_id}", file=sys.stderr)
            raise SystemExit(1)
        sha256, size = digest(path)
        plugins[plugin_id] = {
            "version": version,
            "url": f"{base}/{path.name}",
            "sha256": sha256,
            "size": size,
        }
    return dict(sorted(plugins.items()))


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist", default="dist")
    parser.add_argument("--version", required=True)
    parser.add_argument("--out")
    parser.add_argument("--channel", default="stable")
    parser.add_argument("--rollout", type=int, default=100)
    parser.add_argument("--base-url")
    parser.add_argument("--notes-url")
    parser.add_argument("--plugins-dir")
    args = parser.parse_args()

    if not 0 <= args.rollout <= 100:
        print("rollout must be 0-100", file=sys.stderr)
        return 1

    dist = Path(args.dist)
    if not dist.is_dir():
        print(f"missing dist directory: {dist}", file=sys.stderr)
        return 1
    base = (args.base_url or DEFAULT_BASE).format(version=args.version).rstrip("/")
    notes = (args.notes_url or DEFAULT_NOTES).format(version=args.version)

    assets: dict[str, dict] = {}
    packages: dict[str, dict] = {}
    runtimes: dict[str, dict] = {}
    for path in sorted(dist.iterdir()):
        runtime = match_runtime(path.name, args.version)
        if runtime is not None:
            key, program = runtime
            sha256, size = digest(path)
            bundle = runtimes.setdefault(key, {"files": {}})
            bundle["files"][program] = {
                "url": f"{base}/{path.name}",
                "sha256": sha256,
                "size": size,
                "kind": "binary",
            }
            continue
        for pattern, key, kind in PATTERNS:
            match = pattern.match(path.name)
            if not match:
                continue
            found = match.group("version")
            if found != args.version:
                print(
                    f"{path.name}: version {found} does not match --version {args.version}",
                    file=sys.stderr,
                )
                return 1
            if key in assets and KIND_RANK.get(kind, 0) <= KIND_RANK.get(assets[key]["kind"], 0):
                # Keep the stronger asset for this key (AppImage can be
                # swapped in place; a .deb next to it is package-manager
                # material only).
                if kind == "deb":
                    sha256, size = digest(path)
                    packages[key] = {
                        "url": f"{base}/{path.name}",
                        "sha256": sha256,
                        "size": size,
                        "kind": kind,
                    }
                break
            sha256, size = digest(path)
            assets[key] = {
                "url": f"{base}/{path.name}",
                "sha256": sha256,
                "size": size,
                "kind": kind,
            }
            break

    if not assets:
        print(f"no release artifacts found in {dist}", file=sys.stderr)
        return 1

    manifest = {
        "version": args.version,
        "channel": args.channel,
        "published_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "notes_url": notes,
        "rollout": args.rollout,
        "assets": dict(sorted(assets.items())),
    }
    if packages:
        manifest["packages"] = dict(sorted(packages.items()))
    if runtimes:
        manifest["runtimes"] = {
            key: {"files": dict(sorted(bundle["files"].items()))}
            for key, bundle in sorted(runtimes.items())
        }
    plugins = scan_plugins(Path(args.plugins_dir), base) if args.plugins_dir else {}
    if plugins:
        manifest["plugins"] = plugins
    out = Path(args.out) if args.out else dist / "update.json"
    out.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(
        f"wrote {out} ({len(assets)} platform asset(s), "
        f"{len(packages)} package(s), rollout {args.rollout}%)"
    )
    for key in sorted(assets):
        print(f"  {key}: {assets[key]['kind']} {assets[key]['size']} bytes")
    for key in sorted(packages):
        print(f"  {key} package: {packages[key]['kind']} {packages[key]['size']} bytes")
    for key in sorted(runtimes):
        programs = ", ".join(sorted(runtimes[key]["files"]))
        print(f"  {key} runtime: {programs}")
    if plugins:
        print(f"{len(plugins)} plugin update package(s)")
        for plugin_id, entry in plugins.items():
            print(f"  {plugin_id}: {entry['version']} {entry['size']} bytes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
