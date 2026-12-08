use anyhow::Result;
use std::path::Path;

/// Launch the native standalone desktop window on Windows using Edge WebView2 (`tao` + `wry`).
/// Blocks the main thread until the user closes the window, then returns cleanly so the caller
/// can shut down `llama-server` and background services.
#[cfg(windows)]
pub fn run_native_window(url: &str, data_dir: &Path) -> Result<()> {
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoop},
        window::WindowBuilder,
    };
    use wry::WebViewBuilder;

    let webview_data = data_dir.join("webview2");
    let _ = std::fs::create_dir_all(&webview_data);
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &webview_data);

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Antigravity Local")
        .with_inner_size(LogicalSize::new(1400.0, 920.0))
        .with_min_inner_size(LogicalSize::new(420.0, 620.0))
        .build(&event_loop)
        .map_err(|e| anyhow::anyhow!("Failed to create desktop window: {}", e))?;

    let _webview = WebViewBuilder::new()
        .with_url(url)
        .with_new_window_req_handler(|req_url, _features| {
            // Keep loopback navigation inside the app window; ignore popups safely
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
