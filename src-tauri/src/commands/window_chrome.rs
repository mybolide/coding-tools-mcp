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
    let _ = main_window(&app)?;
    let app_for_main = app.clone();
    app.run_on_main_thread(move || {
        if let Ok(window) = main_window(&app_for_main) {
            restore_and_focus_window(&window);
        }
    })
    .map_err(|err| AppError::Message(format!("显示窗口失败: {err}")))?;

    #[cfg(windows)]
    {
        let app_followup = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
            let app_inner = app_followup.clone();
            let _ = app_followup.run_on_main_thread(move || {
                if let Ok(window) = main_window(&app_inner) {
                    ensure_windows_foreground(&window);
                }
            });
        });
    }
    Ok(())
}

fn restore_and_focus_window(window: &WebviewWindow) {
    let _ = window.unminimize();
    let _ = window.show();
    ensure_window_on_visible_monitor(window);
    #[cfg(windows)]
    force_raise_windows_hwnd(window);
    let _ = window.set_focus();
}

/// Check whether a physical window rectangle `(x, y, width, height)` has at least
/// an `80x80` visible overlap with any connected monitor and is not parked at
/// minimized sentinel coordinates.
pub fn window_overlaps_any_monitor(
    window_rect: (i32, i32, u32, u32),
    monitors: &[(i32, i32, u32, u32)],
) -> bool {
    let (wx, wy, ww, wh) = window_rect;
    if wx <= -10_000 || wy <= -10_000 || ww == 0 || wh == 0 {
        return false;
    }
    if monitors.is_empty() {
        return true;
    }
    let wx2 = wx.saturating_add(ww as i32);
    let wy2 = wy.saturating_add(wh as i32);
    let min_visible_w = 80.min(ww as i32);
    let min_visible_h = 80.min(wh as i32);

    monitors.iter().any(|&(mx, my, mw, mh)| {
        if mw == 0 || mh == 0 {
            return false;
        }
        let mx2 = mx.saturating_add(mw as i32);
        let my2 = my.saturating_add(mh as i32);
        let ix1 = wx.max(mx);
        let iy1 = wy.max(my);
        let ix2 = wx2.min(mx2);
        let iy2 = wy2.min(my2);
        (ix2 - ix1) >= min_visible_w && (iy2 - iy1) >= min_visible_h
    })
}

fn ensure_window_on_visible_monitor(window: &WebviewWindow) {
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else {
        return;
    };
    let monitors: Vec<(i32, i32, u32, u32)> = window
        .available_monitors()
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            let p = m.position();
            let s = m.size();
            (p.x, p.y, s.width, s.height)
        })
        .collect();
    if !window_overlaps_any_monitor((pos.x, pos.y, size.width, size.height), &monitors) {
        let _ = window.center();
    }
}

#[cfg(windows)]
fn force_raise_windows_hwnd(window: &WebviewWindow) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
        SetForegroundWindow, SetWindowPos, ShowWindow, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE,
        SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW,
    };

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }

        let fg_hwnd = GetForegroundWindow();
        let fg_tid = if !fg_hwnd.0.is_null() {
            GetWindowThreadProcessId(fg_hwnd, None)
        } else {
            0
        };
        let cur_tid = GetCurrentThreadId();
        let target_tid = GetWindowThreadProcessId(hwnd, None);

        let attached_fg =
            fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let attached_target = target_tid != 0
            && target_tid != cur_tid
            && target_tid != fg_tid
            && AttachThreadInput(cur_tid, target_tid, true).as_bool();

        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);

        if attached_target {
            let _ = AttachThreadInput(cur_tid, target_tid, false);
        }
        if attached_fg {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

#[cfg(windows)]
fn ensure_windows_foreground(window: &WebviewWindow) {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    if unsafe { GetForegroundWindow() } != hwnd {
        force_raise_windows_hwnd(window);
        let _ = window.set_focus();
    }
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
        clamp_normal_window_size, window_overlaps_any_monitor, DEFAULT_WINDOW_HEIGHT,
        DEFAULT_WINDOW_WIDTH, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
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

    #[test]
    fn detects_offscreen_and_minimized_sentinel_positions_across_monitors() {
        let monitors = vec![(0, 0, 2560, 1440), (2560, 0, 2560, 1440)];
        assert!(window_overlaps_any_monitor(
            (1200, 381, 1056, 719),
            &monitors
        ));
        assert!(window_overlaps_any_monitor(
            (2800, 120, 1040, 680),
            &monitors
        ));
        assert!(!window_overlaps_any_monitor(
            (-32000, -32000, 1040, 680),
            &monitors
        ));
        assert!(!window_overlaps_any_monitor(
            (5300, 200, 1040, 680),
            &monitors
        ));
    }
}
