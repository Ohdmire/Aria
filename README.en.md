<p align="center">
  <img src="icons/icon.png" alt="Aria" width="240">
</p>

<p align="center">
  <a href="README.md">简体中文</a> | <strong>English</strong>
</p>

# Aria

**Aria** -- **A**TRI **R**hythm **I**nteractive **A**nimation  
Live osu! storyboard desktop wallpaper

<p align="center">
  <img src="preview.png" alt="Aria preview">
</p>

## Quick Start

### Windows

Download and install the `.exe` from Releases to get started.

The installer **no longer bundles ffmpeg**:
- **Aria still runs without it**; only a few features such as video storyboards and video duration probing are unavailable.
- When needed, download it from <https://ffmpeg.org/download.html>, extract it and add its `bin` folder to `PATH`, or manually specify `ffmpeg` / `ffprobe` under **Settings → Paths**.

### Linux (Wayland / KDE Plasma 6)

On Arch Linux, you can use the packaging script to build and install a local pacman package (includes the main app, desktop entry, and KDE wallpaper plugin):

```bash
packaging/arch/build-package.sh
sudo pacman -U packaging/arch/aria-*.pkg.tar.zst
```

On other distributions or for local development, build and run directly (requires Rust, CMake, Qt6 Quick/Qml development packages, and Vulkan drivers):

```bash
scripts/build-kde-plugin.sh --install   # Build native QML plugin + install wallpaper package
cargo build --release
./target/release/aria
```

## Key Features

- **Storyboard support** — Enjoy osu! storyboards on your desktop!
- **Player replay support** — Play local replays with automatic timing and aim trajectory optimization
- **Dual-client support** — Works with both osu!stable and osu!lazer
- **Flexible song selection** — Filter your library by collection, star rating, keyword, storyboard/video only, or replays only
- **Visual enhancement** — FSR / Anime4K upscaling for sharper videos and backgrounds

## Notes

- Settings and playlists are stored in `%APPDATA%\com.ohdmire.aria\` (Linux: `~/.local/share/com.ohdmire.aria/`)
- For desktop attachment test results and constraints on Windows build 26200, see [docs/desktop-wallpaper.md](docs/desktop-wallpaper.md)
- For Linux/Wayland implementation details and limitations, see [docs/linux-wayland.md](docs/linux-wayland.md)

## Open-Source Libraries

- [osu-replay-render](https://github.com/Ohdmire/osu-replay-render) — storyboard / replay rendering core, osu!stable and lazer library parsing
- [kira](https://github.com/tesselode/kira) / [Symphonia](https://github.com/pdeljanov/Symphonia) — audio engine and decoding
- [SoundTouch](https://codeberg.org/soundtouch/soundtouch) (LGPL-2.1) — BGM time-stretching
- [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui) — application framework (Zed's GPU UI library)

osu! is a game by Ppy Pty Ltd. This project is not affiliated with ppy. · MIT License

## Building & Packaging from Source

Build only the main binary:

```bash
cargo build --release
```

### Windows Installer (`packaging/windows/build-installer.ps1`)

Built with NSIS 3.x (`packaging/windows/aria.nsi`). Install NSIS first (`winget install NSIS.NSIS`):

```powershell
# Build release and package to dist\aria-<version>-win64-setup.exe
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1

# Package only
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1 -SkipBuild

# Specify a custom makensis.exe path
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1 -Nsis "D:\nsis\makensis.exe"
```

### Arch Linux Package (`packaging/arch/build-package.sh`)

Creates a source archive from the current working tree and uses `packaging/arch/PKGBUILD.in` with `makepkg` to build both the main app and the KDE Plasma 6 wallpaper plugin, outputting `packaging/arch/aria-<version>-<pkgrel>-x86_64.pkg.tar.zst` (requires `rust`, `cargo`, `git`, `cmake`, `qt6-base`, `qt6-declarative`, `pkgconf`, `makepkg`, and `zstd`):

```bash
# Build local pacman package
packaging/arch/build-package.sh

# Keep packaging/arch/build-<version> build directory for debugging
packaging/arch/build-package.sh --keep-build

# Install the generated package
sudo pacman -U packaging/arch/aria-<version>-*.pkg.tar.zst
```

### KDE Plasma 6 Wallpaper Plugin (`scripts/build-kde-plugin.sh`)

Build or install only the native QML plugin `libariaplugin.so` (Arch: `qt6-base qt6-declarative`; Debian/Ubuntu: `qt6-base-dev qt6-declarative-dev`):

```bash
scripts/build-kde-plugin.sh             # Build only; output goes to kde/wallpaper
scripts/build-kde-plugin.sh --install   # Build and install to ~/.local/share/plasma/wallpapers/com.ohdmire.aria
```

## Sponsor

Thanks for your support~

<p align="center">
  <a href="https://ifdian.net/a/ATRI1024">
    <img src="https://img.shields.io/badge/Aifadian-Support%20My%20Work-946CE6?style=for-the-badge" />
  </a>
</p>

## Special Thanks

- [xlfish233](https://osu.ppy.sh/users/34424018) — Token Provider
- [Citrusis](https://osu.ppy.sh/users/30298378) — Logo Design
- pxyxy — 5 CNY sponsorship~
- [telecomadm1145](https://osu.ppy.sh/users/30656658) — 5 CNY sponsorship~
- 有人 — 5 CNY sponsorship~
- 七海灯子 — 30 CNY sponsorship~ ```Wishing for a cinema mod```
