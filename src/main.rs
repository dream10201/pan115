#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod api;
mod app;
mod assets;
mod config;
mod crypt;
mod drive;
mod login;
mod offline;
mod runtime;
mod settings;
mod transfers;
mod trash;
mod ui;
mod update;
mod workspace;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};

use app::AppRoot;
use config::Config;

fn main() {
    gpui_kit::application().with_assets(assets::AppAssets).run(|cx| {
        gpui_kit::init(cx);
        actions::bind_keys(cx);
        drive::bind_keys(cx);
        let mode = if Config::load().dark { ThemeMode::Dark } else { ThemeMode::Light };
        Theme::change(mode, None, cx);

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1200.), px(780.)), cx))),
            window_min_size: Some(size(px(960.), px(620.))),
            titlebar: Some(TitlebarOptions { title: Some("Pan115".into()), ..Default::default() }),
            app_id: Some("pan115".into()),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| AppRoot::new(window, cx)))
            .expect("failed to open the main window");
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
