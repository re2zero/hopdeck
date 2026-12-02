// Windows: GUI subsystem so launching hopdeck-console.exe does not
// open an extra console window alongside the console UI.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod console;
mod ipc;

use console::Console;
use dtk_gpui::icons::DtkIconState;
use dtk_gpui::theme::{ColorType, DtkTheme, SizeMode};
use gpui_kit::{
    App, AppContext, Bounds, TitlebarOptions, WindowBackgroundAppearance, WindowBounds,
    WindowDecorations, WindowOptions, point, px, size,
};

/// Mesa's legacy `r600` driver (TeraScale GPUs such as Caicos) corrupts
/// wgpu's GL rendering, and those GPUs have no hardware Vulkan either
/// (RADV starts at GCN). wgpu therefore has no working accelerated path
/// on them, so select Mesa's software rasterizer before EGL/GL
/// initialises. An explicit `LIBGL_ALWAYS_SOFTWARE` in the environment
/// wins (e.g. `0` to test a fixed driver).
#[cfg(target_os = "linux")]
fn force_software_gl_on_legacy_radeon() {
    if std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_some() {
        return;
    }
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("card") {
            continue;
        }
        let Ok(driver) = std::fs::read_link(entry.path().join("device/driver")) else {
            continue;
        };
        if driver.file_name().is_some_and(|name| name == "radeon") {
            log::info!("legacy radeon GPU: using software rendering");
            std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
            return;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn force_software_gl_on_legacy_radeon() {}

/// Initial DTK color type. DTK itself asks the platform; a standalone
/// console has no DConfig seam here, so `HOPDECK_CONSOLE_THEME=dark`
/// overrides the light default (the titlebar menu switches at runtime).
fn initial_color_type() -> ColorType {
    match std::env::var("HOPDECK_CONSOLE_THEME").as_deref() {
        Ok("dark") => ColorType::Dark,
        _ => ColorType::Light,
    }
}

fn main() {
    // The debug log bar's facade capture must exist before any
    // dependency logs: install it ahead of the window.
    let log_sink = console::logbar::LogSink::new();
    let log_level = console::logbar::initial_level();
    console::logbar::install_facade_logger(log_sink.clone(), log_level);

    force_software_gl_on_legacy_radeon();

    gpui_kit::application()
        // Icon SVGs resolve through the asset source; without this every
        // Icon paints blank (element tree still registers, so tests pass).
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            // DTK look: palette + gpui-kit theme JSON mapping + DCI
            // icons. `D_DTK_SIZEMODE=1` selects the compact metrics.
            DtkTheme::init_with_size_mode(cx, initial_color_type(), SizeMode::from_env());
            DtkIconState::init(cx);
            // dtk-gpui 0.1.1 embeds only a base icon set by default; the
            // console uses standard DTK names (dialog-ok, window-close,
            // go-previous, …) that live in the system theme, so opt back
            // into the DSG/XDG lookup chain (Linux only).
            dtk_gpui::icons::set_system_icons(true);

            // The console keeps a fixed product height (design D16): content
            // switches must not resize the window. The user may still resize it.
            let bounds = Bounds {
                origin: point(px(120.), px(80.)),
                size: size(px(1180.), px(780.)),
            };
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(960.), px(680.))),
                app_id: Some("hopdeck-console".into()),
                // Taskbar / alt-tab identity; the visible title is drawn
                // by the DTK titlebar.
                titlebar: Some(TitlebarOptions {
                    title: Some(console::WINDOW_TITLE.into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                // Client-side decorations: the DTK Titlebar is the only
                // one. Its window buttons (menu/minimize/maximize/close)
                // only render in this mode.
                window_decorations: Some(WindowDecorations::Client),
                // The rounded DTK shell needs a transparent surface so the
                // corners outside `WindowFrame`'s radius stay clear.
                window_background: WindowBackgroundAppearance::Transparent,
                ..Default::default()
            };

            // Open directly (`App::open_window`), not through
            // `gpui_kit::open_window`: the latter wraps the view in
            // gpui-component's Root, whose WindowBorder adds a second
            // transparent margin and its own rounded border around the
            // DTK shell.
            let mut console_entity = None;
            cx.open_window(options, |window, cx| {
                let entity = cx.new(|cx| Console::new(window, cx, log_sink.clone()));
                console_entity = Some(entity.clone());
                entity
            })
            .expect("failed to open console window");
            let console = console_entity.expect("console entity captured");

            // On X11 WMs without _GTK_FRAME_EXTENTS support (dde-kwin
            // among them) gpui falls back to server decorations; strip the
            // WM frame ourselves so the DTK titlebar stays the only one.
            console::window_deco::strip_server_frame();

            ipc::spawn(cx, console.downgrade());
        });
}
