//! 缆擎 CablePilot 桌面客户端入口。
//!
//! 模块组织见 `lib.rs`；启动流程：没有 `setup.json` → 显示使用方式向导（不建库）；
//! 已选 Solo → 打开本机数据；已选 Business → 服务器配对页。

use cablepilot_desktop::{actions, app};
use gpui_kit::{px, size, AppContext as _, Bounds, WindowBounds, WindowOptions};

#[cfg(windows)]
unsafe extern "system" {
    fn SetProcessDpiAwarenessContext(context: isize) -> i32;
}

fn initial_window_bounds(cx: &mut gpui_kit::App) -> WindowBounds {
    let Some(state) = cablepilot_desktop::config::load_window_state() else {
        return WindowBounds::Windowed(Bounds::centered(None, size(px(1280.), px(800.)), cx));
    };
    let displays = cx
        .displays()
        .iter()
        .map(|display| {
            let bounds = display.bounds();
            (
                f32::from(bounds.origin.x),
                f32::from(bounds.origin.y),
                f32::from(bounds.origin.x + bounds.size.width),
                f32::from(bounds.origin.y + bounds.size.height),
            )
        })
        .collect::<Vec<_>>();
    let state = state.clamped_to_displays(&displays);
    let bounds = Bounds::new(
        gpui_kit::point(px(state.x), px(state.y)),
        size(px(state.width), px(state.height)),
    );
    if state.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }
}

fn main() {
    #[cfg(windows)]
    let _ = unsafe { SetProcessDpiAwarenessContext(-4) };

    // sqlx 需要 Tokio 运行时；GPUI 有自己的 UI 线程，两者分开。
    let runtime = tokio::runtime::Runtime::new().expect("无法启动后台运行时");
    let handle = runtime.handle().clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            // 使用任何 GPUI Kit 组件前必须先初始化。
            gpui_kit::init(cx);
            cablepilot_desktop::theme::apply(cx);
            cx.bind_keys(actions::key_bindings());
            cx.set_menus(actions::menus());
            let options = WindowOptions {
                window_bounds: Some(initial_window_bounds(cx)),
                window_min_size: Some(size(px(960.), px(640.))),
                titlebar: Some(gpui_kit::TitlebarOptions {
                    title: Some("缆擎 CablePilot".into()),
                    appears_transparent: false,
                    ..Default::default()
                }),
                app_id: Some("CablePilot".into()),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let app = cx.new(|_| app::CablePilotApp::new(handle));
                app.update(cx, |app, cx| app.track_window_bounds(window, cx));
                app
            })
            .expect("无法打开窗口");
        });
    drop(runtime);
}
