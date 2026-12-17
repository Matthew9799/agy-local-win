//! Windows Service integration (`agy-local-win.exe service install|uninstall|start|stop|status`).
//! On Windows, compiles with the native `windows-service` crate SCM dispatcher and
//! installs itself via `sc.exe` so BOTH `llama-server` and the Antigravity Web UI
//! launch automatically at boot with zero external wrapper (no NSSM required).

use anyhow::Result;

pub const SERVICE_NAME: &str = "AgyLocalWin";
pub const SERVICE_DISPLAY_NAME: &str = "Antigravity Local AI Workspace (llama.cpp + Web UI)";

pub fn install_service() -> Result<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe = std::env::current_exe()?;
        let bin_path = format!("\"{}\" service run", exe.display());
        let out = std::process::Command::new("sc.exe")
            .args([
                "create",
                SERVICE_NAME,
                &format!("binPath= {}", bin_path),
                "start=",
                "auto",
                &format!("DisplayName= {}", SERVICE_DISPLAY_NAME),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "sc.exe create failed (run as Administrator): {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = std::process::Command::new("sc.exe")
            .args([
                "failure",
                SERVICE_NAME,
                "reset=",
                "86400",
                "actions=",
                "restart/5000/restart/15000/restart/30000",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        Ok(format!(
            "Installed Windows Service '{}' (auto-start on boot, auto-restart on failure).",
            SERVICE_NAME
        ))
    }
    #[cfg(not(windows))]
    {
        Ok(format!(
            "Windows Service install is Windows-only (service name: '{}'). On Linux use systemd or `agy-local-win serve`.",
            SERVICE_NAME
        ))
    }
}

pub fn uninstall_service() -> Result<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("sc.exe").args(["stop", SERVICE_NAME]).creation_flags(CREATE_NO_WINDOW).output();
        let out = std::process::Command::new("sc.exe").args(["delete", SERVICE_NAME]).creation_flags(CREATE_NO_WINDOW).output()?;
        if !out.status.success() {
            anyhow::bail!("sc.exe delete failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        Ok(format!("Uninstalled Windows Service '{}'.", SERVICE_NAME))
    }
    #[cfg(not(windows))]
    {
        Ok("Windows Service uninstall is Windows-only.".to_string())
    }
}

pub fn control_service(action: &str) -> Result<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("sc.exe").args([action, SERVICE_NAME]).creation_flags(CREATE_NO_WINDOW).output()?;
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(combined.trim().to_string())
    }
    #[cfg(not(windows))]
    {
        Ok(format!("Service action '{}' is Windows-only.", action))
    }
}

#[cfg(windows)]
pub fn run_windows_service_dispatcher() -> Result<()> {
    use std::ffi::OsString;
    use std::time::Duration;
    use windows_service::{
        define_windows_service,
        service::{
            ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
            ServiceType,
        },
        service_control_handler::{self, ServiceControlHandlerResult},
        service_dispatcher,
    };

    define_windows_service!(ffi_service_main, agy_service_main);

    fn agy_service_main(_arguments: Vec<OsString>) {
        // Windows services start with CWD = C:\Windows\system32. Anchor the
        // process at the executable's directory so any relative path a user
        // puts in config.json (model_path, extra workspace roots, extra_args
        // file paths) resolves predictably instead of against system32.
        // Best-effort: a failure here only degrades relative-path handling.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                use std::os::windows::ffi::OsStrExt;
                use windows_sys::Win32::System::Environment::SetCurrentDirectoryW;
                let wide: Vec<u16> = dir
                    .as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                unsafe {
                    SetCurrentDirectoryW(wide.as_ptr());
                }
            }
        }

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let shutdown_tx = std::sync::Mutex::new(Some(shutdown_tx));
        let event_handler = move |control_event| -> ServiceControlHandlerResult {
            match control_event {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    if let Some(tx) = shutdown_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };

        if let Ok(status_handle) = service_control_handler::register(SERVICE_NAME, event_handler) {
            let _ = status_handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::Running,
                controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
                exit_code: ServiceExitCode::Win32(0),
                checkpoint: 0,
                wait_hint: Duration::default(),
                process_id: None,
            });

            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(async move {
                let _ = crate::server::serve_forever(None, Some(shutdown_rx)).await;
            });

            let _ = status_handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::Stopped,
                controls_accepted: ServiceControlAccept::empty(),
                exit_code: ServiceExitCode::Win32(0),
                checkpoint: 0,
                wait_hint: Duration::default(),
                process_id: None,
            });
        }
    }

    service_dispatcher::start(SERVICE_NAME, ffi_service_main)?;
    Ok(())
}

#[cfg(not(windows))]
pub fn run_windows_service_dispatcher() -> Result<()> {
    anyhow::bail!("Windows SCM dispatcher is only available on Windows targets.")
}
