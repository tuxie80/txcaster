#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod dlna;
mod ffmpeg;
mod gui;
mod http_server;
mod i18n;
mod icons;
mod mpv_player;
mod net_utils;
mod prefs;
mod rtx_vsr;
mod subtitles;
mod theme;
mod upscale;

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;

pub const APP_ICON_PNG: &[u8] = include_bytes!("../assets/AppIcon.png");
pub const OUTRO_CARD_JPG: &[u8] = include_bytes!("../assets/outro_card.jpg");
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
        start_local: false,
        start_shaded: false,
        theme_override: None,
        lang_override: None,
        screenshot_out: None,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--autoplay" => cfg.autoplay = true,
            "--local" => cfg.start_local = true,
            "--shade" => cfg.start_shaded = true,
            "--version" | "-V" => {
                println!("TxCaster v{APP_VERSION}");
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

    let init_size = if cfg.start_shaded && !cfg.start_local {
        [960.0, 96.0]
    } else {
        [1000.0, 860.0]
    };
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(format!("TxCaster v{APP_VERSION}"))
        .with_inner_size(init_size)
        .with_min_inner_size([740.0, 84.0])
        .with_drag_and_drop(true)
        .with_app_id("eu.tuxie.txcaster");

    #[cfg(target_os = "macos")]
    {
        viewport = viewport
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false)
            .with_title_shown(false)
            .with_titlebar_buttons_shown(false);
    }

    #[cfg(not(target_os = "macos"))]
    {
        viewport = viewport.with_decorations(false);
    }

    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }

    // On Linux X11, enforce VBlank synchronization at the Mesa / NVIDIA OpenGL driver level
    // BEFORE eframe creates the GL context so fullscreen local playback is tear-free even
    // when a compositor unredirects fullscreen windows. (Wayland is tear-free by protocol.)
    // Also force `LC_NUMERIC=C` before winit / GTK3 call `setlocale(LC_ALL, "")`, because
    // `libmpv`'s `mpv_create()` refuses to initialize under comma-decimal locales (e.g. `cs_CZ`).
    // Note: POSIX gives `LC_ALL` precedence over `LC_NUMERIC`, so if `LC_ALL` is set we preserve
    // it into `LANG`/`LC_MESSAGES` and remove `LC_ALL` while still single-threaded.
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("__GL_SYNC_TO_VBLANK").is_none() {
            // Safety: single-threaded startup before spawning any worker threads.
            unsafe { std::env::set_var("__GL_SYNC_TO_VBLANK", "1") };
        }
        if std::env::var_os("vblank_mode").is_none() {
            unsafe { std::env::set_var("vblank_mode", "3") };
        }
        if let Some(lc_all) = std::env::var_os("LC_ALL").filter(|v| !v.is_empty()) {
            if std::env::var_os("LANG").is_none_or(|v| v.is_empty()) {
                unsafe { std::env::set_var("LANG", &lc_all) };
            }
            if std::env::var_os("LC_MESSAGES").is_none_or(|v| v.is_empty()) {
                unsafe { std::env::set_var("LC_MESSAGES", &lc_all) };
            }
            unsafe { std::env::remove_var("LC_ALL") };
        }
        unsafe { std::env::set_var("LC_NUMERIC", "C") };
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mpv_player::ensure_c_numeric_locale_startup();

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let mut cfg_opt = Some(cfg);
    let res = eframe::run_native(
        "TxCaster",
        options,
        Box::new(move |cc| {
            Ok(Box::new(gui::TxCasterApp::new(
                cc,
                cfg_opt.take().unwrap(),
            )))
        }),
    );
    // Ensure detached HTTP / reqwest / OpenGL driver threads can never keep a zombie process alive
    // after TxCasterApp::on_exit and TxCasterApp::drop have finished GL teardown, TV stop, and cleanup.
    if res.is_ok() {
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        std::process::exit(0);
    }
    res
}
