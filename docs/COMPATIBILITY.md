# Aether compatibility

Aether targets **desktop PC platforms**, with **Linux as the primary platform**
(x86_64 and arm64). Windows and macOS remain buildable secondary targets. Mobile
(Android/iOS) and embedded targets are deliberately out of scope for now; the UI
is still optimized for a 900×600+ desktop window.

## Release matrix

| Platform | Architecture | Package | Minimum target |
| --- | --- | --- | --- |
| Linux | x86_64 | `.deb`, `.AppImage` | glibc detected from the build artifact into `Depends` (default 2.39; see below) |
| Linux | arm64 | `.deb`, `.AppImage` | Same; built on ubuntu-22.04-arm runners |
| Windows | x86_64 | `setup.exe`, portable `.zip` | Windows 10/11 |
| Windows | arm64 | `setup.exe`, portable `.zip` | Windows 11 on Arm |
| macOS | universal | `.dmg` | macOS 11+ (Apple Silicon + Intel) |

Only `release/*` branches are built. The branch suffix must match
`Cargo.toml`’s version, e.g. `release/0.1.0`. `main` and feature branches never
publish packages.

## Runtime notes

- **Native rendering.** Slint uses the winit backend with the femtovg/OpenGL
  renderer and a software fallback. There is no WebView, Chromium or Electron.
- **Proxy.** HTTP/HTTPS and SOCKS5/SOCKS5h proxies work end to end (daemon
  settings or `AETHER_PROXY`); `system` mode honors `HTTP_PROXY`/`ALL_PROXY` and
  falls back to GNOME (`gsettings`) / KDE (`kioslaverc`) desktop settings,
  including a desktop-configured PAC URL.
  PAC is only configured via `AETHER_PAC_URL` / `--pac-url` or daemon settings;
  selecting it in the UI bounces back with a hint. It is evaluated in the Host
  (`rquickjs` sandbox) and passed to HTTP/media plugins per task. **WPAD
  autodiscovery is not supported** (an empty script URL is deliberately not
  autodetected, to avoid a hijack surface).
- **System tray.** One Slint `SystemTrayIcon` covers all platforms: Linux
  StatusNotifierItem (ksni; needs a host — GNOME requires the AppIndicator
  extension), Windows notification area, macOS `NSStatusItem`. On Linux
  without a hosting watcher the icon stays unregistered and closing the window
  keeps the default behaviour (quit) instead of hiding into nothing. The macOS
  tray compiles in CI (check-only) but its menu-bar interaction is verified
  manually; treat macOS tray bugs as runtime-only until a macOS runner can
  drive the menu bar. On GNOME/Wayland a background app cannot focus or raise
  itself; the window is sized and recreated (a 0x0 startup surface is never
  mappable), and when the Window Calls extension is available it is put on top
  until the user focuses it. Without that extension the compositor decides
  placement, so the window may stay behind. On X11 the close button minimizes
  instead of unmapping (winit panics when hiding a focused X11 window).
- **Display servers.** Linux builds support Wayland and X11. The packages
  depend on the usual `libwayland`, `libxkbcommon`, `libx11` and `libgl1`/
  `libegl1` libraries; desktops normally provide them.
- **Fonts.** Text shaping uses the system font stack with font fallback
  (fontique). Linux recommends `fonts-noto-cjk` for the Chinese UI (the `.deb`
  declares it as a recommendation). Windows uses the installed CJK fonts and
  macOS uses PingFang.
- **Windows runtime.** Windows binaries are built with the static MSVC runtime
  (`+crt-static`), so no separate Visual C++ Redistributable is required.
- **AppImage.** The AppImage relies on the host’s graphics/font libraries and
  glibc. If FUSE is unavailable, run it with
  `--appimage-extract-and-run` or install `libfuse2`.
- **Low-resource builds.** Release builds use LTO, stripping and a native
  architecture (no cross-architecture emulation); the software renderer is
  available as a fallback on systems without usable OpenGL.

## Packaging caveats

- macOS builds are **ad-hoc signed and not notarized**. Notarization requires a
  paid Apple Developer account and is not planned for now; see
  [SIGNING.md](SIGNING.md). On recent macOS, use System Settings → Privacy &
  Security → Open Anyway, or build from source.
- Windows installers are **not code-signed**. Authenticode is not planned for
  now (Linux is the priority). Use `SHA256SUMS`; a free OSS certificate may be
  revisited later.
- Linux `.deb` minimum glibc is **detected from the build artifact, not a
  fixed distro claim**: `make deb` runs `objdump -T target/release/aether`,
  takes the highest `GLIBC_*` symbol version and writes it into
  `Depends: libc6 (>= …)`; if detection returns nothing it defaults to
  **2.39** (`Makefile:15-18`). In CI, the `version` job runs on
  `ubuntu-24.04` to prepare release metadata, while the actual Linux build
  jobs run on `ubuntu-22.04` / `ubuntu-22.04-arm`
  (`.github/workflows/package.yml:21,44,47`). The AppImage's glibc baseline
  likewise follows the artifact. Older distros need Flatpak or a rebuild on
  an older base image; Flatpak is not part of the current matrix.
- macOS Intel support is provided by the universal binary. There is no 32-bit
  Linux/Windows build.

## CI / local checks

The GitHub Actions workflow is `.github/workflows/package.yml`:

- Linux x86_64: `ubuntu-22.04`
- Linux arm64: `ubuntu-22.04-arm`
- Windows x86_64: `windows-latest`
- Windows arm64: `windows-11-arm`
- macOS universal: `macos-15`
- All artifacts are attached to a **draft** GitHub release.

Local Linux checks:

```bash
make check
make deb ARCH=amd64   # or ARCH=arm64 on an arm64 host
```
