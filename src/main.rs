// Release builds do not open a console window. Keep a console in debug builds
// so `cargo run` can report panics (including those inside native callbacks).
// Child processes (wsl.exe, curl.exe) still use CREATE_NO_WINDOW.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[macro_use]
extern crate rust_i18n;

i18n!("locales", fallback = "en");

mod app;
mod ui;

use std::borrow::Cow;

use app::{apply_theme, RuskerApp};
use gpui_kit::{
    assets, component::TitleBar, open_window, px, size, AppContext as _, AssetSource, Bounds,
    SharedString, TaskExt as _, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions,
};
use rusker_desktop::settings::{AppSettings, SettingsStore};

// The default `Assets` bundle only carries gpui-component's own icons; embed
// the extra Lucide icons the app uses on top of it.
gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Container,
        Layers2,
        Database,
        Upload,
        Download,
        Eraser,
        BrushCleaning,
        Info,
        ListFilter,
        Package,
        ArrowUp,
        ArrowDown,
        Folder,
        ExternalLink,
        TriangleAlert,
        CircleQuestionMark,
        Trash,
        Link,
        Waypoints,
        Import
    ]
);

const APP_LOGO_PATH: &str = "icons/rusker.png";

struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path == APP_LOGO_PATH {
            return Ok(Some(Cow::Borrowed(include_bytes!(
                "../assets/icons/rusker-128.png"
            ))));
        }
        if let Some(data) = ExtraIcons.load(path)? {
            return Ok(Some(data));
        }
        assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut names = assets::Assets.list(path)?;
        names.extend(ExtraIcons.list(path)?);
        if APP_LOGO_PATH.starts_with(path) {
            names.push(APP_LOGO_PATH.into());
        }
        Ok(names)
    }
}

fn main() {
    // A second launch shows the running window and exits.
    let activation = match rusker_desktop::single_instance::acquire() {
        rusker_desktop::single_instance::Instance::Primary(requests) => {
            std::cell::Cell::new(Some(requests))
        }
        rusker_desktop::single_instance::Instance::Secondary => return,
    };
    let (settings_store, settings, load_error) = match SettingsStore::discover() {
        Ok(store) => match store.load() {
            Ok(settings) => (Some(store), settings, None),
            Err(error) => (Some(store), AppSettings::default(), Some(Err(error))),
        },
        Err(error) => (None, AppSettings::default(), Some(Ok(error))),
    };
    // Before any text is produced, including the warning below.
    rusker_desktop::i18n::apply(settings.language);
    let settings_warning = load_error.map(|error| match error {
        Err(error) => t!("main.settings_corrupt", error = error).into_owned(),
        Ok(error) => error.to_string(),
    });

    gpui_kit::application()
        .with_assets(AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // Always animate: page, sidebar and settings transitions play
            // even when the OS asks for reduced motion (Windows "Animation
            // effects" off), which would otherwise freeze them on the end
            // frame.
            gpui_kit::base::set_reduce_motion_preference(
                gpui_kit::base::ReduceMotionPreference::Allow,
                cx,
            );
            apply_theme(settings.theme, cx);
            // In-app title bar (gpui-component `TitleBar`): the native caption
            // is hidden, the app draws its own bar and window controls. On
            // Windows the controls map to native hit-test areas, so Snap
            // Layouts and the system menu keep working.
            let options = WindowOptions {
                // Center on the primary display's visible area (also clamps
                // the size to the screen on small displays).
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1280.), px(800.)),
                    cx,
                ))),
                window_min_size: Some(size(px(1040.), px(680.))),
                titlebar: Some(TitlebarOptions {
                    // Still used for the taskbar / Alt+Tab entry.
                    title: Some("Rusker Desktop".into()),
                    ..TitleBar::title_bar_options()
                }),
                // Ask Linux compositors for client-side decorations so they
                // do not draw a second, native title bar.
                window_decorations: cfg!(target_os = "linux").then_some(WindowDecorations::Client),
                app_id: Some("dev.rusker.desktop".into()),
                ..TitleBar::window_options()
            };
            open_window(options, cx, move |window, cx| {
                cx.new(|cx| {
                    let mut app = RuskerApp::new(
                        window,
                        cx,
                        settings_store.clone(),
                        settings.clone(),
                        settings_warning.clone(),
                    );
                    app.startup_runtime_host(cx);
                    app.start_tray_polling(window, cx);
                    if let Some(requests) = activation.take() {
                        app.listen_for_activation(requests, window, cx);
                    }
                    app
                })
            })
            .detach_and_log_err(cx);
        });
}
