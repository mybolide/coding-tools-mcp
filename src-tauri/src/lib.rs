#![cfg_attr(target_os = "windows", allow(linker_messages))]

mod access_log;
mod actions;
mod app_state;
mod audit;
mod auth;
mod commands;
mod data;
mod error;
pub mod harness;
mod health;
mod mcp;
mod platform;
mod runtime;
mod secret;
mod settings;
pub mod tools;
mod tunnel;
mod update;
mod workspace;

use app_state::AppState;
use commands::{
    check_app_update, clear_all_logs, create_workspace, delete_frp_profile, delete_workspace,
    discover_upstream_tools, get_actions_runtime_status, get_app_settings, get_audit_config,
    get_audit_record, get_audit_stats, get_download_config, get_frp_snippet, get_last_workspace_id,
    get_proxy, get_runtime_status, get_shared_secret, get_webview_memory_sample,
    get_workspace_secret, hide_to_tray, install_software, list_frp_profiles, list_software,
    list_workspaces, open_http_access_log_directory, open_url, open_workspace_directory,
    query_audit_records, query_http_access_logs, quit_app, read_workspace_logs,
    recreate_ui_webview, regenerate_shared_secret, regenerate_workspace_secret,
    restart_actions_runtime, restart_runtime, restart_tunnel, run_health_checks, save_frp_profile,
    set_audit_config, set_download_config, set_last_workspace, set_proxy, set_shared_secret,
    set_workspace_secret, show_main_window, start_actions_runtime, start_runtime, start_tunnel,
    stop_actions_runtime, stop_runtime, stop_tunnel, test_tunnel, uninstall_software,
    update_workspace,
};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, WindowEvent};

#[cfg(target_os = "windows")]
fn signal_existing_instance() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, EVENT_MODIFY_STATE,
    };

    let Ok(mutex) = (unsafe {
        CreateMutexW(
            None,
            false,
            w!("Local\\CodingToolsMcpDesktop-SingleInstance"),
        )
    }) else {
        eprintln!("创建应用单实例锁失败，为避免误清理其他实例的 frpc，本次启动已取消");
        return false;
    };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let _ = unsafe { CloseHandle(mutex) };
        if let Ok(event) = unsafe {
            OpenEventW(
                EVENT_MODIFY_STATE,
                false,
                w!("Local\\CodingToolsMcpDesktop-ShowWindow"),
            )
        } {
            let _ = unsafe { SetEvent(event) };
            let _ = unsafe { CloseHandle(event) };
        }
        return false;
    }

    // Keep mutex handle for process lifetime (do not CloseHandle).
    let _ = INSTANCE_MUTEX.set(mutex.0 as usize);

    let Ok(event) = (unsafe {
        CreateEventW(
            None,
            false,
            false,
            w!("Local\\CodingToolsMcpDesktop-ShowWindow"),
        )
    }) else {
        return true;
    };
    // Pass the handle as usize so the waiter thread is Send (HANDLE is !Send).
    let event_bits = event.0 as usize;
    std::thread::spawn(move || {
        use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
        let event = HANDLE(event_bits as *mut std::ffi::c_void);
        loop {
            let _ = unsafe { WaitForSingleObject(event, INFINITE) };
            if let Some(app) = SHOW_APP_HANDLE.get() {
                let _ = commands::window_chrome::show_main_window(app.clone());
            }
        }
    });
    true
}

#[cfg(target_os = "windows")]
static SHOW_APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
static INSTANCE_MUTEX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
fn acquire_single_instance() -> bool {
    signal_existing_instance()
}

#[cfg(not(target_os = "windows"))]
fn acquire_single_instance() -> bool {
    true
}

fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let show_i = MenuItem::with_id(app, "show", "显示窗口", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_i, &quit_i])?;

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("Coding Tools MCP")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                let _ = commands::window_chrome::show_main_window(app.clone());
            }
            "quit" => {
                commands::window_chrome::persist_normal_window_size(app);
                commands::window_chrome::arm_allow_exit();
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                let _ = commands::window_chrome::show_main_window(tray.app_handle().clone());
            }
            _ => {}
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if !acquire_single_instance() {
        return;
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            app.manage(AppState::new().expect("failed to load app state"));
            commands::window_chrome::apply_startup_window_bounds(app.handle());
            // 上一次异常退出可能留下仍在运行的隧道子进程；先按镜像路径清理，
            // 避免它们继续持有工作区目录并触发系统授权弹窗，随后恢复重启前处于运行中的工作区服务。
            let startup_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let _ = tunnel::terminate_recorded_tunnel_children_on_startup().await;
                commands::runtime::restore_active_runtimes_on_startup(&startup_handle).await;
            });
            // Recover FRP clients that stay alive while the public proxy dies
            // (common after install/restart network blips).
            tunnel::ensure_frp_health_loop();
            setup_tray(app)?;
            #[cfg(target_os = "windows")]
            {
                let _ = SHOW_APP_HANDLE.set(app.handle().clone());
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_workspaces,
            create_workspace,
            discover_upstream_tools,
            update_workspace,
            open_workspace_directory,
            open_url,
            check_app_update,
            get_audit_config,
            set_audit_config,
            clear_all_logs,
            query_audit_records,
            get_audit_record,
            get_audit_stats,
            query_http_access_logs,
            open_http_access_log_directory,
            delete_workspace,
            start_runtime,
            stop_runtime,
            get_runtime_status,
            start_actions_runtime,
            stop_actions_runtime,
            get_actions_runtime_status,
            restart_runtime,
            restart_actions_runtime,
            get_frp_snippet,
            start_tunnel,
            stop_tunnel,
            run_health_checks,
            get_workspace_secret,
            set_workspace_secret,
            regenerate_workspace_secret,
            get_shared_secret,
            set_shared_secret,
            regenerate_shared_secret,
            read_workspace_logs,
            list_frp_profiles,
            save_frp_profile,
            delete_frp_profile,
            get_app_settings,
            restart_tunnel,
            test_tunnel,
            set_last_workspace,
            get_last_workspace_id,
            list_software,
            install_software,
            uninstall_software,
            get_download_config,
            set_download_config,
            get_proxy,
            set_proxy,
            get_webview_memory_sample,
            recreate_ui_webview,
            hide_to_tray,
            show_main_window,
            quit_app,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| match event {
            tauri::RunEvent::ExitRequested { api, .. }
                if commands::ui_memory::should_prevent_exit() =>
            {
                // While recreating the UI WebView we temporarily destroy the main
                // window; without prevent_exit Tauri would quit the whole process
                // and take MCP/FRP down with it (0.1.30 regression).
                api.prevent_exit();
            }
            tauri::RunEvent::Exit => {
                commands::window_chrome::persist_normal_window_size(app_handle);
                // 隧道子进程必须随应用一起退出。macOS 上残留的 frpc / cloudflared
                // 仍以工作区目录为 cwd 存活，会持续触发文件夹授权弹窗，且用户
                // 关掉界面后依然反复出现。
                tunnel::terminate_children_on_exit();
            }
            tauri::RunEvent::WindowEvent { label, event, .. } => {
                if label != "main" {
                    return;
                }
                match event {
                    WindowEvent::Resized(_) => {
                        if let Some(window) = app_handle.get_webview_window("main") {
                            commands::window_chrome::record_normal_window_size(&window);
                        }
                    }
                    WindowEvent::CloseRequested { api, .. } => {
                        commands::window_chrome::persist_normal_window_size(app_handle);
                        if commands::window_chrome::should_intercept_close() {
                            api.prevent_close();
                            let _ = app_handle.emit("close-requested", ());
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        });
}
