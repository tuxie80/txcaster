#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod dlna;
mod ffmpeg;
mod gui;
mod http_server;
mod i18n;
mod icons;
mod net_utils;
mod prefs;
mod shell;
mod subtitles;
mod theme;

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;

pub const APP_ICON_PNG: &[u8] = include_bytes!("../assets/AppIcon.png");
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

fn load_app_icon() -> Option<Arc<egui::IconData>> {
    let img = image::load_from_memory(APP_ICON_PNG).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(Arc::new(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }))
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cfg = gui::LaunchConfig {
        initial_file: None,
        autoplay: false,
        theme_override: None,
        lang_override: None,
        screenshot_out: None,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--autoplay" => cfg.autoplay = true,
            "--version" | "-V" => {
                println!("TxCaster v{APP_VERSION}");
                return Ok(());
            }
            "--register-context-menu" => {
                if let Err(e) = shell::register_context_menu(i18n::Lang::detect_system()) {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
                println!("Windows context menu registered.");
                return Ok(());
            }
            "--unregister-context-menu" => {
                let _ = shell::unregister_context_menu();
                println!("Windows context menu removed.");
                return Ok(());
            }
            "--theme" if i + 1 < args.len() => {
                i += 1;
                cfg.theme_override = theme::ThemeId::from_cli(&args[i]);
            }
            "--lang" if i + 1 < args.len() => {
                i += 1;
                cfg.lang_override = i18n::Lang::from_cli(&args[i]);
            }
            "--screenshot" if i + 1 < args.len() => {
                i += 1;
                cfg.screenshot_out = Some(PathBuf::from(&args[i]));
            }
            other if !other.starts_with('-') && cfg.initial_file.is_none() => {
                cfg.initial_file = Some(PathBuf::from(other));
            }
            _ => {}
        }
        i += 1;
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(format!("TxCaster v{APP_VERSION}"))
        .with_inner_size([860.0, 780.0])
        .with_min_inner_size([700.0, 600.0])
        .with_drag_and_drop(true)
        .with_app_id("eu.tuxie.txcaster");

    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let mut cfg_opt = Some(cfg);
    eframe::run_native(
        "TxCaster",
        options,
        Box::new(move |cc| {
            Ok(Box::new(gui::TxCasterApp::new(
                cc,
                cfg_opt.take().unwrap(),
            )))
        }),
    )
}
