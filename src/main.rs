// Without this Windows opens a console next to the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod complete;
mod config;
mod db;
mod format;
mod frame;
mod grid;
mod http;
mod net;
mod syntax;
mod text;
mod theme;
mod ui;
mod view;
mod wireguard;

use gpui::{
    App, Bounds, KeyBinding, PromptLevel, TitlebarOptions, Window, WindowBounds, WindowOptions,
    actions, prelude::*, px, size,
};

actions!(dataview, [Quit, FullScreen, SwitchTheme]);

/// Without a graphics card GPUI draws with the software Vulkan driver, and the one of
/// Ubuntu 22.04 leaves the window black on X11. OpenGL draws right there, so hide Vulkan.
#[cfg(target_os = "linux")]
fn draw_without_card() {
    let card = |dir: &str, name: &str| {
        let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
        files.into_iter().any(|file| file.file_name().to_string_lossy().starts_with(name))
    };
    let picked = |name| std::env::var_os(name).is_some();
    if card("/dev/dri", "renderD") || card("/dev", "nvidia") {
        return;
    }
    if !picked("VK_ICD_FILENAMES") && !picked("VK_DRIVER_FILES") {
        // SAFETY: the first thing main does, no other thread runs yet.
        unsafe { std::env::set_var("VK_ICD_FILENAMES", "/dev/null") };
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    draw_without_card();
    // Two TLS providers are linked in, so libraries that rely on a default need one picked.
    rustls::crypto::aws_lc_rs::default_provider().install_default().ok();
    gpui_platform::application().run(|cx: &mut App| {
        text::bind_keys(cx);
        grid::bind_keys(cx);
        view::query::bind_keys(cx);
        ui::use_own_dialogs(cx);
        cx.bind_keys([
            KeyBinding::new(secondary!("q"), Quit, None),
            KeyBinding::new("f11", FullScreen, None),
        ]);
        let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
        let title = TitlebarOptions { title: Some("Dataview".into()), ..Default::default() };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(title),
            app_id: Some("dataview".into()),
            // Windows takes it from the program, and Wayland from the installed .desktop file.
            #[cfg(target_os = "linux")]
            icon: image::load_from_memory(include_bytes!("../assets/logo.png"))
                .ok()
                .map(|icon| std::sync::Arc::new(icon.into_rgba8())),
            ..Default::default()
        };
        let window = cx.open_window(options, |window, cx| {
            let workspace = cx.new(|cx| app::Workspace::new(window, cx));
            let watched = workspace.clone();
            window.on_window_should_close(cx, move |window, cx| {
                if watched.update(cx, |workspace, cx| workspace.unsaved(cx)) {
                    ask_to_quit(window, cx);
                    return false;
                }
                true
            });
            workspace
        });
        cx.spawn(async move |cx| match window.await {
            Ok(window) => cx.update(|cx| {
                cx.on_action(move |_: &Quit, cx| {
                    // Later, because the window is still busy with the key press right now.
                    cx.defer(move |cx| {
                        let quit = window.update(cx, |workspace, window, cx| {
                            if workspace.unsaved(cx) {
                                ask_to_quit(window, cx);
                            } else {
                                cx.quit();
                            }
                        });
                        quit.ok();
                    });
                });
                cx.on_action(move |_: &FullScreen, cx| {
                    cx.defer(move |cx| {
                        window.update(cx, |_, window, _| window.toggle_fullscreen()).ok();
                    });
                });
                cx.on_action(move |_: &SwitchTheme, cx| {
                    cx.defer(move |cx| {
                        let switch = window.update(cx, |workspace, window, cx| {
                            workspace.switch_theme(window, cx)
                        });
                        switch.ok();
                    });
                });
                cx.activate(true);
            }),
            Err(err) => {
                eprintln!("Could not open a window: {err:#}");
                std::process::exit(1);
            }
        })
        .detach();
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
}

fn ask_to_quit(window: &mut Window, cx: &mut App) {
    let detail = "Some tabs have unsaved work or an open transaction.";
    let answers = ["Quit", "Cancel"];
    let answer = window.prompt(PromptLevel::Warning, "Quit?", Some(detail), &answers, cx);
    cx.spawn(async move |cx| {
        if answer.await == Ok(0) {
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}
