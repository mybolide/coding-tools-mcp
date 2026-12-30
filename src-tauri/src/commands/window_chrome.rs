use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use tauri::{AppHandle, LogicalSize, Manager, Size, WebviewWindow};

use crate::app_state::AppState;
use crate::error::{AppError, AppResult};

pub const DEFAULT_WINDOW_WIDTH: u32 = 1040;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 680;
pub const MIN_WINDOW_WIDTH: u32 = 840;
pub const MIN_WINDOW_HEIGHT: u32 = 500;
const MAX_RESTORE_WINDOW_WIDTH: u32 = 1200;
const MAX_RESTORE_WINDOW_HEIGHT: u32 = 780;

/// When true, CloseRequested may destroy the window / exit the process.
static ALLOW_EXIT: AtomicBool = AtomicBool::new(false);
/// In-memory normal (non-maximized, non-snapped) logical inner size.
static LAST_NORMAL_SIZE: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// Intercept user close (show confirm / keep running) unless quitting or UI recreate.
pub fn should_intercept_close() -> bool {
    !ALLOW_EXIT.load(Ordering::SeqCst) && !crate::commands::ui_memory::should_prevent_exit()
}

fn main_window(app: &AppHandle) -> AppResult<WebviewWindow> {
    app.get_webview_window("main")
        .or_else(|| {
            app.webview_windows()
                .into_iter()
                .find(|(label, _)| !label.starts_with("__"))
                .map(|(_, w)| w)
        })
        .ok_or_else(|| AppError::Message("找不到主窗口".into()))
}

fn last_normal_window_size() -> Option<(u32, u32)> {
    LAST_NORMAL_SIZE.lock().ok().and_then(|guard| *guard)
}

/// Clamp a requested logical inner size so restarts and WebView recreates always
/// stay within a comfortable normal desktop window footprint on high-DPI screens.
pub fn clamp_normal_window_size(
    requested: (u32, u32),
    monitor_logical: Option<(u32, u32)>,
) -> (u32, u32) {
    let raw_w = if requested.0 == 0 {
        DEFAULT_WINDOW_WIDTH
    } else {
        requested.0
    };
    let raw_h = if requested.1 == 0 {
        DEFAULT_WINDOW_HEIGHT
    } else {
        requested.1
    };

    if let Some((mon_w, mon_h)) = monitor_logical.filter(|(w, h)| *w > 0 && *h > 0) {
        let screen_max_w = ((mon_w as f64) * 0.82).round() as u32;
        let margin_max_w = mon_w.saturating_sub(64);
        let max_w = screen_max_w
            .min(margin_max_w)
            .clamp(640, MAX_RESTORE_WINDOW_WIDTH);
        let min_w = MIN_WINDOW_WIDTH.min(max_w);

        let screen_max_h = ((mon_h as f64) * 0.78).round() as u32;
        let margin_max_h = mon_h.saturating_sub(96);
        let max_h = screen_max_h
            .min(margin_max_h)
            .clamp(460, MAX_RESTORE_WINDOW_HEIGHT);
        let min_h = MIN_WINDOW_HEIGHT.min(max_h);

        (raw_w.clamp(min_w, max_w), raw_h.clamp(min_h, max_h))
    } else {
        (
            raw_w.clamp(MIN_WINDOW_WIDTH, MAX_RESTORE_WINDOW_WIDTH),
            raw_h.clamp(MIN_WINDOW_HEIGHT, MAX_RESTORE_WINDOW_HEIGHT),
        )
    }
}

pub fn monitor_logical_size(window: &WebviewWindow) -> Option<(u32, u32)> {
    let monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten())?;
    let scale = monitor.scale_factor();
    if !scale.is_finite() || scale <= 0.25 {
        return None;
    }
    let size = monitor.size();
    let width = ((size.width as f64) / scale).round() as u32;
    let height = ((size.height as f64) / scale).round() as u32;
    (width > 0 && height > 0).then_some((width, height))
}

pub fn record_normal_window_size(window: &WebviewWindow) {
    if crate::commands::ui_memory::should_prevent_exit() {
        return;
    }
    if !window.is_visible().unwrap_or(false)
        || window.is_minimized().unwrap_or(false)
        || window.is_maximized().unwrap_or(false)
        || window.is_fullscreen().unwrap_or(false)
    {
        return;
    }
    let (Ok(inner), Ok(scale)) = (window.inner_size(), window.scale_factor()) else {
        return;
    };
    if !scale.is_finite() || scale <= 0.25 {
        return;
    }
    let width = ((inner.width as f64) / scale).round() as u32;
    let height = ((inner.height as f64) / scale).round() as u32;
    if width < MIN_WINDOW_WIDTH || height < MIN_WINDOW_HEIGHT {
        return;
    }
    let monitor = monitor_logical_size(window);
    if let Some((mon_w, mon_h)) = monitor {
        // Skip snapped / near-fullscreen sizes so restarting opens a normal floating window.
        if width > ((mon_w as f64) * 0.85).round() as u32
            || height > ((mon_h as f64) * 0.82).round() as u32
        {
            return;
        }
    }
    let clamped = clamp_normal_window_size((width, height), monitor);
    if let Ok(mut guard) = LAST_NORMAL_SIZE.lock() {
        *guard = Some(clamped);
    }
}

pub fn target_normal_window_size(window: &WebviewWindow, is_maximized: bool) -> (u32, u32) {
    let monitor = monitor_logical_size(window);
    if !is_maximized {
        if let (Ok(inner), Ok(scale)) = (window.inner_size(), window.scale_factor()) {
            if scale.is_finite() && scale > 0.25 && inner.width >= 200 && inner.height >= 200 {
                let logical = (
                    ((inner.width as f64) / scale).round() as u32,
                    ((inner.height as f64) / scale).round() as u32,
                );
                return clamp_normal_window_size(logical, monitor);
            }
        }
    }
    let fallback =
        last_normal_window_size().unwrap_or((DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT));
    clamp_normal_window_size(fallback, monitor)
}

pub fn persist_normal_window_size(app: &AppHandle) {
    if let Ok(window) = main_window(app) {
        record_normal_window_size(&window);
    }
    let Some((width, height)) = last_normal_window_size() else {
        return;
    };
    if let Some(state) = app.try_state::<AppState>() {
        let _ = state.with_data(|store| store.set_window_bounds(width, height));
    }
}

pub fn apply_startup_window_bounds(app: &AppHandle) {
    let Ok(window) = main_window(app) else {
        return;
    };
    let saved = app
        .try_state::<AppState>()
        .and_then(|state| state.with_data(|store| Ok(store.window_bounds())).ok())
        .flatten();
    let requested = saved.unwrap_or((DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT));
    let target = clamp_normal_window_size(requested, monitor_logical_size(&window));
    if let Ok(mut guard) = LAST_NORMAL_SIZE.lock() {
        *guard = Some(target);
    }
    let _ = window.unmaximize();
    let _ = window.set_size(Size::Logical(LogicalSize::new(
        target.0 as f64,
        target.1 as f64,
    )));
    let _ = window.center();
}

#[tauri::command]
pub fn hide_to_tray(app: AppHandle) -> AppResult<()> {
    persist_normal_window_size(&app);
    let window = main_window(&app)?;
    window
        .hide()
        .map_err(|err| AppError::Message(format!("隐藏窗口失败: {err}")))?;
    Ok(())
}

#[tauri::command]
pub fn show_main_window(app: AppHandle) -> AppResult<()> {
    let window = main_window(&app)?;
    let _ = window.unminimize();
    window
        .show()
        .map_err(|err| AppError::Message(format!("显示窗口失败: {err}")))?;
    let _ = window.set_focus();
    Ok(())
}

#[tauri::command]
pub fn quit_app(app: AppHandle) -> AppResult<()> {
    persist_normal_window_size(&app);
    arm_allow_exit();
    app.exit(0);
    Ok(())
}

pub fn arm_allow_exit() {
    ALLOW_EXIT.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_normal_window_size, DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MIN_WINDOW_HEIGHT,
        MIN_WINDOW_WIDTH,
    };

    #[test]
    fn clamps_oversized_and_high_dpi_laptop_windows_to_normal_footprint() {
        // 1920x1080 @ 150% DPI => 1280x720 logical screen
        let hi_dpi = clamp_normal_window_size((1280, 800), Some((1280, 720)));
        assert!(hi_dpi.0 <= 1050, "width should fit comfortably: {hi_dpi:?}");
        assert!(
            hi_dpi.1 <= 562,
            "height should leave taskbar margin: {hi_dpi:?}"
        );
        assert!(hi_dpi.0 >= MIN_WINDOW_WIDTH);
        assert!(hi_dpi.1 >= MIN_WINDOW_HEIGHT);

        // 2560x1440 @ 100% DPI => caps oversized restore back to normal window cap
        let desktop = clamp_normal_window_size((2200, 1300), Some((2560, 1440)));
        assert_eq!(desktop, (1200, 780));

        // Zero/uninitialized dimensions fall back to 1040x680 default
        let default_size = clamp_normal_window_size((0, 0), Some((1920, 1080)));
        assert_eq!(default_size, (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT));
    }
}
