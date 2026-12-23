//! Aria —— osu! storyboard 桌面动态壁纸播放器。
//!
//! - 默认:GPUI 窗口 + 系统托盘,spawn 自身 `--wallpaper` 渲染子进程;
//! - `--wallpaper`:winit + wgpu 渲染进程,stdin/stdout JSON-lines 受控。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod ctl;
mod ipc;
#[cfg(target_os = "linux")]
mod kde;
#[cfg(target_os = "linux")]
mod dmabuf;
mod gpui_ui;
mod hotkeys;
mod i18n;
mod lazer;
mod loader;
mod logging;
mod playlist;
mod settings;
mod soundtouch;
mod tray;
mod stable;
mod wall;
mod we_bridge;

#[cfg(windows)]
pub use aria::win;
#[cfg(target_os = "linux")]
pub use aria::wayland as win;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--wallpaper") {
        std::process::exit(wall::main());
    }
    #[cfg(windows)]
    if args.iter().any(|a| a == "--install-we") {
        let _ = logging::init();
        let elevated = args.iter().any(|a| a == "--elevated");
        let mut we_dir: Option<std::path::PathBuf> = None;
        let mut pkg_dir: Option<std::path::PathBuf> = None;
        let mut i = 0;
        while i < args.len() {
            if args[i] == "--we-dir" {
                if let Some(val) = args.get(i + 1) {
                    we_dir = Some(std::path::PathBuf::from(val));
                    i += 2;
                    continue;
                }
            } else if args[i] == "--we-pkg" {
                if let Some(val) = args.get(i + 1) {
                    pkg_dir = Some(std::path::PathBuf::from(val));
                    i += 2;
                    continue;
                }
            }
            i += 1;
        }
        match we_bridge::install_we_wallpaper_with(we_dir, pkg_dir, elevated) {
            Ok(dst) => {
                println!("已导入 Wallpaper Engine 控制壁纸: {}", dst.display());
                return;
            }
            Err(e) => {
                eprintln!("导入 Wallpaper Engine 控制壁纸失败: {e}");
                std::process::exit(1);
            }
        }
    }
    #[cfg(target_os = "linux")]
    if args.iter().any(|a| a == "--restore-wallpaper") {
        if let Err(e) = kde::restore_wallpaper() {
            eprintln!("还原桌面壁纸失败: {e}");
        }
        return;
    }
    let _ = args;
    gpui_ui::run();
}
