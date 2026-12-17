use anyhow::Result;
use std::path::Path;

/// Point WebView2's user-data folder at the app data dir. MUST run before any
/// thread is spawned: `std::env::set_var` is unsound while other threads may
/// read the environment concurrently (and unsafe in edition 2024). Review
/// P1-7: this used to happen inside run_native_window, after main.rs had
/// already spawned the server thread.
#[cfg(windows)]
pub fn prepare_webview_data_dir(data_dir: &Path) {
    let webview_data = data_dir.join("webview2");
    let _ = std::fs::create_dir_all(&webview_data);
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &webview_data);
}

#[cfg(not(windows))]
pub fn prepare_webview_data_dir(_data_dir: &Path) {}

#[cfg(windows)]
fn apply_dark_obsidian_frame(hwnd: isize) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            dwAttribute: u32,
            pvAttribute: *const core::ffi::c_void,
            cbAttribute: u32,
        ) -> i32;
    }
    const DWMWA_USE_IMMUTABLE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    const DWMWA_TEXT_COLOR: u32 = 36;

    let dark: u32 = 1;
    let corner: u32 = 2; // DWMWCP_ROUND
    let caption_bgr: u32 = 0x0000_0000; // Pitch black #000000 matching .topbar & .sidebar
    let border_bgr: u32 = 0x0020_1E1E; // Subtle obsidian #1E1E20 window hairline
    let text_bgr: u32 = 0x00E7_E4E4; // Crisp zinc-200 #E4E4E7 titlebar text
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMUTABLE_DARK_MODE, (&dark as *const u32).cast(), 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&corner as *const u32).cast(), 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, (&caption_bgr as *const u32).cast(), 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&border_bgr as *const u32).cast(), 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, (&text_bgr as *const u32).cast(), 4);
    }
}

/// Launch the native standalone desktop window on Windows using Edge WebView2 (`tao` + `wry`).
/// Applies Win32 DWM pitch-black obsidian caption/border theming, Antigravity window/taskbar
/// icons, and blocks until closed, then triggers clean background cleanup of `llama-server`.
/// `data_dir` is unused here since review P1-7 hoisted the WebView2 user-data-folder
/// setup into `prepare_webview_data_dir` (must run before any thread spawns).
#[cfg(windows)]
pub fn run_native_window(url: &str, _data_dir: &Path) -> Result<()> {
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoop},
        platform::windows::WindowExtWindows,
        window::{Icon, WindowBuilder},
    };
    use wry::WebViewBuilder;

    let icon_bytes = include_bytes!("../static/icon-64.rgba").to_vec();
    let app_icon = Icon::from_rgba(icon_bytes, 64, 64).ok();

    let event_loop = EventLoop::new();
    let mut wb = WindowBuilder::new()
        .with_title("Antigravity Local")
        .with_inner_size(LogicalSize::new(1400.0, 920.0))
        .with_min_inner_size(LogicalSize::new(420.0, 620.0));
    if let Some(ref ic) = app_icon {
        wb = wb.with_window_icon(Some(ic.clone()));
    }
    let window = wb
        .build(&event_loop)
        .map_err(|e| anyhow::anyhow!("Failed to create desktop window: {}", e))?;

    if let Some(ref ic) = app_icon {
        window.set_taskbar_icon(Some(ic.clone()));
    }
    apply_dark_obsidian_frame(window.hwnd());

    let _webview = WebViewBuilder::new()
        .with_url(url)
        .with_background_color((0, 0, 0, 255))
        .with_initialization_script("document.documentElement.classList.add('win-desktop-app');")
        .with_new_window_req_handler(|req_url, _features| {
            if req_url.starts_with("http://127.0.0.1") || req_url.starts_with("http://localhost") {
                wry::NewWindowResponse::Allow
            } else {
                wry::NewWindowResponse::Deny
            }
        })
        .build(&window)
        .map_err(|e| anyhow::anyhow!("Failed to initialize WebView2: {}", e))?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *control_flow = ControlFlow::Exit;
        }
    });
}

#[cfg(not(windows))]
pub fn run_native_window(_url: &str, _data_dir: &Path) -> Result<()> {
    anyhow::bail!("Native WebView2 desktop window is only compiled on Windows targets")
}
