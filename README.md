<p align="center">
  <img src="icons/icon.png" alt="Aria" width="240">
</p>

<p align="center">
  <strong>简体中文</strong> | <a href="README.en.md">English</a>
</p>

# Aria

**Aria** -- **A**TRI **R**hythm **I**nteractive **A**nimation ~ 咏叹调
osu! storyboard 动态桌面壁纸

<p align="center">
  <img src="preview.png" alt="Aria 预览">
</p>

## 快速开始

### Windows

Release 下载安装 exe 即用

安装包**不再内置 ffmpeg**:
- **不装也能正常运行**,只是视频 storyboard、视频时长探测等少数功能不可用;
- 需要时自己到 <https://ffmpeg.org/download.html> 下载,解压后把 `bin` 目录加入 PATH,
  或在「设置 → 路径」里手动指定 `ffmpeg` / `ffprobe`;

### Linux(Wayland / KDE Plasma 6)

Arch Linux 可直接用打包脚本构建并安装本地 pacman 包(包含主程序、桌面入口与 KDE 壁纸插件):

```bash
packaging/arch/build-package.sh
sudo pacman -U packaging/arch/aria-*.pkg.tar.zst
```

其它发行版或本地开发可直接编译运行(需要 Rust、CMake、Qt6 Quick/Qml 开发包、Vulkan 驱动):

```bash
scripts/build-kde-plugin.sh --install   # 构建 QML 原生控件 + 安装插件包
cargo build --release
./target/release/aria
```

## 核心特色

- **storyboard支持** —— 享受storyboard!
- **玩家回放支持** —— 支持播放本地回放和自动优化打击时机与光标轨迹
- **双端支持** —— osu!stable与 osu!lazer都可使用
- **随心选歌** —— 曲库可按收藏夹 / 星级 / 关键词 / 仅 storyboard·视频 / 仅含回放过滤
- **画面增强** —— FSR / Anime4K 超分让视频与背景更清晰

## 注意事项

- 设置与播放列表保存在 `%APPDATA%\com.ohdmire.aria\`(Linux:`~/.local/share/com.ohdmire.aria/`)
- 桌面挂接在 26200 上的实测和约束见 [docs/desktop-wallpaper.md](docs/desktop-wallpaper.md)
- Linux/Wayland 的实现方式与限制见 [docs/linux-wayland.md](docs/linux-wayland.md)

## 使用的开源库

- [osu-replay-render](https://github.com/Ohdmire/osu-replay-render) —— storyboard / 回放渲染核心,osu!stable 与 lazer 曲库解析
- [kira](https://github.com/tesselode/kira) / [Symphonia](https://github.com/pdeljanov/Symphonia) —— 音频引擎与解码
- [SoundTouch](https://codeberg.org/soundtouch/soundtouch)(LGPL-2.1) —— BGM 变速
- [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui) —— 应用框架(Zed 的 GPU UI 库)

osu! 是 Ppy Pty Ltd 的游戏;本项目与 ppy 无关 · MIT License

## 从源码构建与打包

仅编译主程序:

```bash
cargo build --release
```

### Windows 安装包(`packaging/windows/build-installer.ps1`)

基于 NSIS 3.x(`packaging/windows/aria.nsi`),构建前需先安装 NSIS(`winget install NSIS.NSIS`):

```powershell
# 编译 release 并打包,输出 dist\aria-<版本>-win64-setup.exe
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1

# 仅打包
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1 -SkipBuild

# 手动指定 makensis.exe 路径
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1 -Nsis "D:\nsis\makensis.exe"
```

### Arch Linux 安装包(`packaging/arch/build-package.sh`)

从当前工作树生成源码归档,通过 `packaging/arch/PKGBUILD.in` 与 `makepkg` 一并编译主程序和 KDE Plasma 6 壁纸插件,输出 `packaging/arch/aria-<版本>-<pkgrel>-x86_64.pkg.tar.zst`(需要 `rust`、`cargo`、`git`、`cmake`、`qt6-base`、`qt6-declarative`、`pkgconf`、`makepkg`、`zstd`):

```bash
# 构建本地 pacman 包
packaging/arch/build-package.sh

# 保留 packaging/arch/build-<版本> 构建目录以便排查
packaging/arch/build-package.sh --keep-build

# 安装生成的包
sudo pacman -U packaging/arch/aria-<版本>-*.pkg.tar.zst
```

### KDE Plasma 6 壁纸插件(`scripts/build-kde-plugin.sh`)

仅构建或安装原生 QML 控件 `libariaplugin.so`(Arch:`qt6-base qt6-declarative`;Debian/Ubuntu:`qt6-base-dev qt6-declarative-dev`):

```bash
scripts/build-kde-plugin.sh             # 仅构建,产物输出到 kde/wallpaper
scripts/build-kde-plugin.sh --install   # 构建并安装到 ~/.local/share/plasma/wallpapers/com.ohdmire.aria
```

## 赞助
感谢支持~
<p align="center">
  <a href="https://ifdian.net/a/ATRI1024">
    <img src="https://img.shields.io/badge/Aifadian-Support%20My%20Work-946CE6?style=for-the-badge" />
  </a>
</p>

## 特别感谢

- [xlfish233](https://osu.ppy.sh/users/34424018) —— Token Provider
- [Citrusis](https://osu.ppy.sh/users/30298378) —— Logo Design
- pxyxy —— 5元赞助~
- [telecomadm1145](https://osu.ppy.sh/users/30656658) —— 5元赞助~
- 有人 —— 5元赞助~
- 七海灯子 —— 30元赞助~ ```许愿一个cinema mod```
