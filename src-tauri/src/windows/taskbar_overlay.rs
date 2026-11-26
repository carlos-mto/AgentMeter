//! Best-effort Windows taskbar docking for Strip mode.
//!
//! Windows exposes taskbar geometry, but it does not provide a supported way
//! for a normal Tauri window to become part of the Windows 11 taskbar. The
//! Strip therefore remains an independent topmost tool window (shown on every
//! virtual desktop, mirrored on each secondary taskbar). While the user
//! opts into this mode, this module docks it immediately left of the
//! notification area (`TrayNotifyWnd`) of the primary taskbar, vertically
//! centred, regardless of which monitor the Strip was on, and restores its
//! place in the topmost z-order after Explorer raises the taskbar. When the
//! primary taskbar is vertical or has no notification area, it falls back to a
//! free snap along the long axis of the nearest taskbar.

use crate::widget::{self, DisplayMode, WidgetPreferences, WidgetState, WINDOW_LABEL};
use std::{
    collections::HashMap,
    mem::size_of,
    thread,
    time::{Duration, Instant},
};
use tauri::{
    AppHandle, Manager, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
        WindowsAndMessaging::{
            EnumWindows, FindWindowExW, GetClassNameW, GetForegroundWindow, GetWindow,
            GetWindowLongPtrW, GetWindowRect, IsWindowVisible, SetWindowLongPtrW, SetWindowPos,
            ShowWindowAsync, GWL_EXSTYLE, GW_HWNDPREV, HWND_TOPMOST, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE,
            WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
        },
    },
};

const ACTIVE_CHECK_INTERVAL: Duration = Duration::from_millis(150);
const INACTIVE_CHECK_INTERVAL: Duration = Duration::from_millis(750);
const TASKBAR_MARGIN: i32 = 4;
const DOCK_GAP: i32 = 4;
const MIN_EXPOSED_TASKBAR_THICKNESS: i32 = 8;
const FULLSCREEN_TOLERANCE: i32 = 2;
const MAX_Z_ORDER_STEPS: usize = 4_096;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ScreenRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl ScreenRect {
    fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    fn center(self) -> (i32, i32) {
        (
            self.left.saturating_add(self.width() / 2),
            self.top.saturating_add(self.height() / 2),
        )
    }

    fn intersection(self, other: Self) -> Option<Self> {
        let intersection = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (intersection.width() > 0 && intersection.height() > 0).then_some(intersection)
    }

    fn covers(self, other: Self, tolerance: i32) -> bool {
        self.left <= other.left.saturating_add(tolerance)
            && self.top <= other.top.saturating_add(tolerance)
            && self.right >= other.right.saturating_sub(tolerance)
            && self.bottom >= other.bottom.saturating_sub(tolerance)
    }

    fn distance_squared_to(self, point: (i32, i32)) -> i64 {
        let dx = if point.0 < self.left {
            i64::from(self.left - point.0)
        } else if point.0 > self.right {
            i64::from(point.0 - self.right)
        } else {
            0
        };
        let dy = if point.1 < self.top {
            i64::from(self.top - point.1)
        } else if point.1 > self.bottom {
            i64::from(point.1 - self.bottom)
        } else {
            0
        };
        dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
    }

    fn horizontal(self) -> bool {
        self.width() >= self.height()
    }
}

impl From<RECT> for ScreenRect {
    fn from(value: RECT) -> Self {
        Self {
            left: value.left,
            top: value.top,
            right: value.right,
            bottom: value.bottom,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Taskbar {
    hwnd: HWND,
    bounds: ScreenRect,
    monitor: ScreenRect,
    primary: bool,
}

fn native_hwnd(window: &WebviewWindow) -> Result<HWND, String> {
    window
        .hwnd()
        .map(|handle| handle.0 as HWND)
        .map_err(|error| error.to_string())
}

fn window_rect(hwnd: HWND) -> Option<ScreenRect> {
    let mut bounds = RECT::default();
    (unsafe { GetWindowRect(hwnd, &mut bounds) } != 0).then(|| bounds.into())
}

fn monitor_rect(hwnd: HWND) -> Option<ScreenRect> {
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then(|| info.rcMonitor.into())
}

fn class_name(hwnd: HWND) -> Option<String> {
    let mut buffer = [0_u16; 96];
    let length = unsafe { GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    (length > 0).then(|| String::from_utf16_lossy(&buffer[..length as usize]))
}

fn is_taskbar_class(class_name: &str) -> bool {
    matches!(class_name, "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

unsafe extern "system" fn collect_taskbars(hwnd: HWND, lparam: LPARAM) -> i32 {
    let Some(class_name) = class_name(hwnd) else {
        return 1;
    };
    if !is_taskbar_class(&class_name) {
        return 1;
    }
    let (Some(bounds), Some(monitor)) = (window_rect(hwnd), monitor_rect(hwnd)) else {
        return 1;
    };
    let taskbars = unsafe { &mut *(lparam as *mut Vec<Taskbar>) };
    taskbars.push(Taskbar {
        hwnd,
        bounds,
        monitor,
        primary: class_name == "Shell_TrayWnd",
    });
    1
}

fn taskbars() -> Vec<Taskbar> {
    let mut taskbars = Vec::new();
    unsafe {
        EnumWindows(
            Some(collect_taskbars),
            (&mut taskbars as *mut Vec<Taskbar>) as LPARAM,
        );
    }
    taskbars
}

fn nearest_taskbar(taskbars: &[Taskbar], window_bounds: ScreenRect) -> Option<&Taskbar> {
    let center = window_bounds.center();
    taskbars
        .iter()
        .min_by_key(|taskbar| taskbar.bounds.distance_squared_to(center))
}

/// The taskbar the Strip can dock on: the primary one, if horizontal.
fn dock_candidate(taskbars: &[Taskbar]) -> Option<&Taskbar> {
    taskbars
        .iter()
        .find(|taskbar| taskbar.primary && taskbar.bounds.horizontal())
}

/// Taskbar to place the Strip on, plus the notification area rect when docking.
fn placement_taskbar(
    taskbars: &[Taskbar],
    window_bounds: ScreenRect,
) -> Option<(&Taskbar, Option<ScreenRect>)> {
    if let Some(taskbar) = dock_candidate(taskbars) {
        if let Some(tray) = tray_notify_rect(taskbar.hwnd) {
            return Some((taskbar, Some(tray)));
        }
    }
    nearest_taskbar(taskbars, window_bounds).map(|taskbar| (taskbar, None))
}

fn snapped_position(window: ScreenRect, taskbar: ScreenRect) -> PhysicalPosition<i32> {
    if taskbar.horizontal() {
        let min_x = taskbar.left.saturating_add(TASKBAR_MARGIN);
        let max_x = taskbar
            .right
            .saturating_sub(window.width())
            .saturating_sub(TASKBAR_MARGIN)
            .max(min_x);
        PhysicalPosition::new(
            window.left.clamp(min_x, max_x),
            taskbar
                .top
                .saturating_add((taskbar.height() - window.height()) / 2),
        )
    } else {
        let min_y = taskbar.top.saturating_add(TASKBAR_MARGIN);
        let max_y = taskbar
            .bottom
            .saturating_sub(window.height())
            .saturating_sub(TASKBAR_MARGIN)
            .max(min_y);
        PhysicalPosition::new(
            taskbar
                .left
                .saturating_add((taskbar.width() - window.width()) / 2),
            window.top.clamp(min_y, max_y),
        )
    }
}

fn tray_notify_rect(taskbar: HWND) -> Option<ScreenRect> {
    let class: Vec<u16> = "TrayNotifyWnd\0".encode_utf16().collect();
    let hwnd = unsafe {
        FindWindowExW(
            taskbar,
            std::ptr::null_mut(),
            class.as_ptr(),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() || unsafe { IsWindowVisible(hwnd) } == 0 {
        return None;
    }
    window_rect(hwnd).filter(|rect| rect.width() > 0)
}

/// True when the Strip can really dock: horizontal primary taskbar with a
/// visible notification area. Otherwise placement falls back to a free snap.
pub fn primary_dock_available() -> bool {
    let taskbars = taskbars();
    dock_candidate(&taskbars).is_some_and(|taskbar| tray_notify_rect(taskbar.hwnd).is_some())
}

fn docked_position(
    window: ScreenRect,
    taskbar: ScreenRect,
    tray_left: i32,
) -> PhysicalPosition<i32> {
    let min_x = taskbar.left.saturating_add(TASKBAR_MARGIN);
    let x = tray_left
        .saturating_sub(window.width())
        .saturating_sub(DOCK_GAP)
        .max(min_x);
    let y = taskbar
        .top
        .saturating_add((taskbar.height() - window.height()) / 2);
    PhysicalPosition::new(x, y)
}

/// Target position for the Strip and whether it is docked to the tray.
fn target_position(
    window: ScreenRect,
    taskbar: &Taskbar,
    tray: Option<ScreenRect>,
) -> (PhysicalPosition<i32>, bool) {
    match tray {
        Some(tray) => (docked_position(window, taskbar.bounds, tray.left), true),
        None => (snapped_position(window, taskbar.bounds), false),
    }
}

fn has_exposed_thickness(bounds: ScreenRect, monitor: ScreenRect) -> bool {
    let Some(exposed) = bounds.intersection(monitor) else {
        return false;
    };
    if bounds.horizontal() {
        exposed.height() >= MIN_EXPOSED_TASKBAR_THICKNESS
    } else {
        exposed.width() >= MIN_EXPOSED_TASKBAR_THICKNESS
    }
}

fn taskbar_is_exposed(taskbar: &Taskbar) -> bool {
    if unsafe { IsWindowVisible(taskbar.hwnd) } == 0 {
        return false;
    }
    has_exposed_thickness(taskbar.bounds, taskbar.monitor)
}

fn is_shell_surface(class_name: &str) -> bool {
    is_taskbar_class(class_name)
        || matches!(
            class_name,
            "Progman"
                | "WorkerW"
                | "NotifyIconOverflowWindow"
                | "TopLevelWindowForOverflowXamlIsland"
                | "XamlExplorerHostIslandWindow"
                | "XamlExplorerHostIslandWindow_WASDK"
        )
}

fn fullscreen_geometry(bounds: ScreenRect, monitor: ScreenRect, above_taskbar: bool) -> bool {
    above_taskbar && bounds.covers(monitor, FULLSCREEN_TOLERANCE)
}

fn foreground_is_fullscreen(foreground: HWND, own: HWND, taskbar: &Taskbar) -> bool {
    if foreground.is_null()
        || foreground == own
        || unsafe { IsWindowVisible(foreground) } == 0
        || class_name(foreground).is_some_and(|name| is_shell_surface(&name))
    {
        return false;
    }
    let (Some(bounds), Some(monitor)) = (window_rect(foreground), monitor_rect(foreground)) else {
        return false;
    };
    fullscreen_on_strip_monitor(
        bounds,
        monitor,
        taskbar.monitor,
        window_is_above(foreground, taskbar.hwnd),
    )
}

fn fullscreen_on_strip_monitor(
    bounds: ScreenRect,
    foreground_monitor: ScreenRect,
    strip_monitor: ScreenRect,
    above_taskbar: bool,
) -> bool {
    foreground_monitor == strip_monitor && fullscreen_geometry(bounds, strip_monitor, above_taskbar)
}

fn overlay_visibility_change(window_visible: bool, should_hide: bool) -> Option<bool> {
    let desired_visible = !should_hide;
    (window_visible != desired_visible).then_some(desired_visible)
}

fn window_is_above(upper: HWND, lower: HWND) -> bool {
    let mut candidate = unsafe { GetWindow(lower, GW_HWNDPREV) };
    for _ in 0..MAX_Z_ORDER_STEPS {
        if candidate.is_null() {
            return false;
        }
        if candidate == upper {
            return true;
        }
        candidate = unsafe { GetWindow(candidate, GW_HWNDPREV) };
    }
    false
}

fn left_button_down() -> bool {
    (unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) }) < 0
}

fn set_visible_without_activation(hwnd: HWND, visible: bool) {
    unsafe {
        ShowWindowAsync(hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
    }
}

/// Tauri's show() can be a no-op if its flags still say visible after Windows
/// hides the HWND during login/resume. Reassert native visibility without focus.
pub(crate) fn restore_companion_visibility(window: &WebviewWindow) -> Result<(), String> {
    let hwnd = native_hwnd(window)?;
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        set_visible_without_activation(hwnd, true);
    }
    Ok(())
}

fn raise_without_activation(hwnd: HWND) -> bool {
    (unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    }) != 0
}

// ── All virtual desktops ────────────────────────────────────────────────────

/// Windows binds ordinary top-level windows to one virtual desktop. Tool
/// windows (no APPWINDOW) are not tracked per desktop, so they show on all.
fn tool_window_ex_style(ex: isize) -> isize {
    (ex | WS_EX_TOOLWINDOW as isize) & !(WS_EX_APPWINDOW as isize)
}

/// Ordinary top-level style: in Alt+Tab and bound to one virtual desktop.
fn normal_window_ex_style(ex: isize) -> isize {
    (ex & !(WS_EX_TOOLWINDOW as isize)) | WS_EX_APPWINDOW as isize
}

/// Make a companion window visible on every virtual desktop.
pub(crate) fn apply_tool_window_style(window: &WebviewWindow) -> Result<(), String> {
    apply_ex_style(window, tool_window_ex_style)
}

fn apply_ex_style(window: &WebviewWindow, want: fn(isize) -> isize) -> Result<(), String> {
    let hwnd = native_hwnd(window)?;
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let updated = want(ex);
        if updated != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated);
        }
        // Re-read the frame so the style change takes effect without moving.
        if SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        ) == 0
        {
            return Err("Windows could not apply the tool-window style".to_string());
        }
    }
    Ok(())
}

// ── Secondary taskbars ──────────────────────────────────────────────────────

const MIRROR_PREFIX: &str = "dock-";
const MIRROR_URL: &str = "widget.html?dock=secondary";
const MIRROR_WIDTH: f64 = 300.0;
const MIRROR_HEIGHT: f64 = 40.0;
const ANCHOR_REFRESH: Duration = Duration::from_secs(2);
const CREATE_RETRY: Duration = Duration::from_secs(3);

fn min_left(rects: &[ScreenRect]) -> Option<i32> {
    rects.iter().map(|rect| rect.left).min()
}

/// Dock anchor for a secondary taskbar: left edge of its clock/notification
/// buttons, or the taskbar's right edge when none is visible.
fn secondary_anchor(taskbar: ScreenRect, tray_left: Option<i32>) -> i32 {
    tray_left.unwrap_or(taskbar.right)
}

/// Windows 10 secondary taskbars: the clock is a native `ClockButton` child.
fn clock_button_left(taskbar: HWND) -> Option<i32> {
    let class: Vec<u16> = "ClockButton ".encode_utf16().collect();
    let hwnd = unsafe {
        FindWindowExW(
            taskbar,
            std::ptr::null_mut(),
            class.as_ptr(),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() || unsafe { IsWindowVisible(hwnd) } == 0 {
        return None;
    }
    window_rect(hwnd)
        .filter(|rect| rect.width() > 0)
        .map(|rect| rect.left)
}

/// (taskbars needing a mirror, mirrors whose taskbar is gone).
fn reconcile(desired: &[isize], existing: &[isize]) -> (Vec<isize>, Vec<isize>) {
    (
        desired
            .iter()
            .copied()
            .filter(|id| !existing.contains(id))
            .collect(),
        existing
            .iter()
            .copied()
            .filter(|id| !desired.contains(id))
            .collect(),
    )
}

/// UI Automation lookup of the XAML clock / notification buttons.
mod uia {
    use super::{ScreenRect, HWND};
    use std::cell::RefCell;
    use windows::{
        core::BSTR,
        Win32::{
            Foundation::HWND as ComHwnd,
            System::{
                Com::{
                    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
                },
                Variant::VARIANT,
            },
            UI::Accessibility::{
                CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_AutomationIdPropertyId,
            },
        },
    };

    thread_local! {
        static AUTOMATION: RefCell<Option<IUIAutomation>> = const { RefCell::new(None) };
    }

    /// Call once on every thread that uses `tray_buttons`.
    pub fn init_com() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
    }

    fn automation() -> Option<IUIAutomation> {
        AUTOMATION.with(|cell| {
            let mut cell = cell.borrow_mut();
            if cell.is_none() {
                *cell =
                    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok();
            }
            cell.clone()
        })
    }

    /// Bounds of the clock / notification buttons of a secondary taskbar.
    pub fn tray_buttons(taskbar: HWND) -> Vec<ScreenRect> {
        let Some(automation) = automation() else {
            return Vec::new();
        };
        (|| -> windows::core::Result<Vec<ScreenRect>> {
            unsafe {
                let root = automation.ElementFromHandle(ComHwnd(taskbar))?;
                let condition = automation.CreatePropertyCondition(
                    UIA_AutomationIdPropertyId,
                    &VARIANT::from(BSTR::from("SystemTrayIcon")),
                )?;
                let found = root.FindAll(TreeScope_Descendants, &condition)?;
                let mut rects = Vec::new();
                for index in 0..found.Length()? {
                    let rect = found.GetElement(index)?.CurrentBoundingRectangle()?;
                    rects.push(ScreenRect {
                        left: rect.left,
                        top: rect.top,
                        right: rect.right,
                        bottom: rect.bottom,
                    });
                }
                Ok(rects)
            }
        })()
        .unwrap_or_default()
    }
}

struct CachedAnchor {
    bounds: ScreenRect,
    tray_left: Option<i32>,
    refreshed: Instant,
}

#[derive(Default)]
struct Mirrors {
    anchors: HashMap<isize, CachedAnchor>,
    requested: HashMap<isize, Instant>,
}

impl Mirrors {
    /// UIA is too slow for every tick: cache per taskbar, refresh every 2 s
    /// or when the taskbar rect changes.
    fn anchor(&mut self, taskbar: &Taskbar) -> i32 {
        let id = taskbar.hwnd as isize;
        let stale = self.anchors.get(&id).is_none_or(|cached| {
            cached.bounds != taskbar.bounds || cached.refreshed.elapsed() >= ANCHOR_REFRESH
        });
        if stale {
            let tray_left = clock_button_left(taskbar.hwnd)
                .or_else(|| min_left(&uia::tray_buttons(taskbar.hwnd)));
            self.anchors.insert(
                id,
                CachedAnchor {
                    bounds: taskbar.bounds,
                    tray_left,
                    refreshed: Instant::now(),
                },
            );
        }
        secondary_anchor(taskbar.bounds, self.anchors[&id].tray_left)
    }
}

fn existing_mirrors(app: &AppHandle) -> Vec<(isize, WebviewWindow)> {
    app.webview_windows()
        .into_iter()
        .filter_map(|(label, window)| {
            let id = label.strip_prefix(MIRROR_PREFIX)?.parse::<isize>().ok()?;
            Some((id, window))
        })
        .collect()
}

/// Tao can re-apply the extended style (show, always-on-top, mode switches) and
/// wipe the tool-window bit, so re-assert it whenever it goes missing.
fn ensure_ex_style(window: &WebviewWindow, want: fn(isize) -> isize) {
    let Ok(hwnd) = native_hwnd(window) else {
        return;
    };
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    if want(ex) != ex {
        let _ = apply_ex_style(window, want);
    }
}

/// Windows must be created on the main thread to avoid deadlocks.
fn request_mirror(app: &AppHandle, taskbar: isize) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let label = format!("{MIRROR_PREFIX}{taskbar}");
        let built = WebviewWindowBuilder::new(&handle, label, WebviewUrl::App(MIRROR_URL.into()))
            .title("AgentMeter Dock")
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(false)
            .focused(false)
            .visible(false)
            .inner_size(MIRROR_WIDTH, MIRROR_HEIGHT)
            .build();
        match built {
            Ok(window) => {
                if let Err(error) = apply_tool_window_style(&window) {
                    eprintln!("could not apply the dock window style: {error}");
                }
            }
            Err(error) => eprintln!("could not create the secondary taskbar Strip: {error}"),
        }
    });
}

/// Keep exactly one mirror Strip per horizontal secondary taskbar while the
/// docked Strip is active and visible; close them all otherwise.
fn sync_mirrors(app: &AppHandle, mirrors: &mut Mirrors, active: bool) {
    let existing = existing_mirrors(app);
    if !active {
        for (_, window) in &existing {
            // destroy(): a normal close is intercepted by the app's close handler.
            let _ = window.destroy();
        }
        mirrors.anchors.clear();
        mirrors.requested.clear();
        return;
    }
    let taskbars: Vec<Taskbar> = taskbars()
        .into_iter()
        .filter(|taskbar| !taskbar.primary && taskbar.bounds.horizontal())
        .collect();
    let desired: Vec<isize> = taskbars.iter().map(|t| t.hwnd as isize).collect();
    let existing_ids: Vec<isize> = existing.iter().map(|(id, _)| *id).collect();
    let (create, close) = reconcile(&desired, &existing_ids);
    mirrors
        .requested
        .retain(|id, _| desired.contains(id) && !existing_ids.contains(id));
    for id in create {
        let due = mirrors
            .requested
            .get(&id)
            .is_none_or(|at| at.elapsed() >= CREATE_RETRY);
        if due {
            mirrors.requested.insert(id, Instant::now());
            request_mirror(app, id);
        }
    }
    for (id, window) in &existing {
        if close.contains(id) {
            let _ = window.destroy();
        } else {
            ensure_ex_style(window, tool_window_ex_style);
        }
    }
    mirrors.anchors.retain(|id, _| desired.contains(id));

    let foreground = unsafe { GetForegroundWindow() };
    for taskbar in &taskbars {
        let id = taskbar.hwnd as isize;
        let Some((_, window)) = existing.iter().find(|(existing_id, _)| *existing_id == id) else {
            continue;
        };
        let Ok(hwnd) = native_hwnd(window) else {
            continue;
        };
        let Some(bounds) = window_rect(hwnd) else {
            continue;
        };
        let should_hide =
            !taskbar_is_exposed(taskbar) || foreground_is_fullscreen(foreground, hwnd, taskbar);
        let visible = unsafe { IsWindowVisible(hwnd) } != 0;
        if should_hide {
            if overlay_visibility_change(visible, true).is_some() {
                set_visible_without_activation(hwnd, false);
            }
            continue;
        }
        // Mirrors never persist positions: move the window directly.
        let position = docked_position(bounds, taskbar.bounds, mirrors.anchor(taskbar));
        if (bounds.left, bounds.top) != (position.x, position.y) {
            let _ = window.set_position(position);
        }
        if overlay_visibility_change(visible, false).is_some() {
            set_visible_without_activation(hwnd, true);
            let _ = raise_without_activation(hwnd);
        }
        if window_is_above(taskbar.hwnd, hwnd) {
            let _ = raise_without_activation(hwnd);
        }
    }
}

pub fn snap_with_preferences(
    app: &AppHandle,
    state: &WidgetState,
    preferences: &WidgetPreferences,
) -> Result<(), String> {
    if preferences.mode() != DisplayMode::Strip || !preferences.taskbar_overlay {
        return Ok(());
    }
    let window = app
        .get_webview_window(WINDOW_LABEL)
        .ok_or_else(|| "widget window is unavailable".to_string())?;
    let hwnd = native_hwnd(&window)?;
    let bounds = window_rect(hwnd).ok_or_else(|| "cannot read Strip position".to_string())?;
    let taskbars = taskbars();
    let (taskbar, tray) = placement_taskbar(&taskbars, bounds)
        .ok_or_else(|| "Windows did not report an available taskbar".to_string())?;
    let (position, _) = target_position(bounds, taskbar, tray);
    if (bounds.left, bounds.top) != (position.x, position.y) {
        widget::move_strip_for_taskbar(&window, state, position)?;
    }
    if !raise_without_activation(hwnd) {
        return Err("Windows could not place the Strip above the taskbar".to_string());
    }
    Ok(())
}

pub fn watch(app: AppHandle) {
    thread::spawn(move || {
        uia::init_com();
        let mut mirrors = Mirrors::default();
        let mut hidden_by_overlay = false;
        loop {
            let state = app.state::<WidgetState>();
            let Ok(preferences) = state.snapshot() else {
                thread::sleep(INACTIVE_CHECK_INTERVAL);
                continue;
            };
            let active = preferences.mode() == DisplayMode::Strip && preferences.taskbar_overlay;
            sync_mirrors(&app, &mut mirrors, active && preferences.visible);
            let Some(window) = app.get_webview_window(WINDOW_LABEL) else {
                thread::sleep(INACTIVE_CHECK_INTERVAL);
                continue;
            };
            let Ok(hwnd) = native_hwnd(&window) else {
                thread::sleep(INACTIVE_CHECK_INTERVAL);
                continue;
            };
            // Tool-window style only while docked; the ordinary Widget and a
            // floating Strip keep normal Alt+Tab / per-desktop behaviour.
            ensure_ex_style(
                &window,
                if active && preferences.visible {
                    tool_window_ex_style
                } else {
                    normal_window_ex_style
                },
            );

            if !active {
                // A queued recovery must not undo a later explicit Hide.
                if !preferences.visible && unsafe { IsWindowVisible(hwnd) } != 0 {
                    set_visible_without_activation(hwnd, false);
                }
                if hidden_by_overlay && preferences.visible {
                    set_visible_without_activation(hwnd, true);
                    let _ = raise_without_activation(hwnd);
                }
                hidden_by_overlay = false;
                thread::sleep(INACTIVE_CHECK_INTERVAL);
                continue;
            }

            let Some(bounds) = window_rect(hwnd) else {
                thread::sleep(ACTIVE_CHECK_INTERVAL);
                continue;
            };
            let taskbars = taskbars();
            let Some((taskbar, tray)) = placement_taskbar(&taskbars, bounds) else {
                thread::sleep(ACTIVE_CHECK_INTERVAL);
                continue;
            };
            let foreground = unsafe { GetForegroundWindow() };
            let should_hide =
                !taskbar_is_exposed(taskbar) || foreground_is_fullscreen(foreground, hwnd, taskbar);

            // Reconcile the HWND, not just our last request. Explorer can hide
            // it independently, and ShowWindowAsync can still be pending.
            // This runs only for an opted-in, visible Strip, never after Hide.
            if let Some(visible) =
                overlay_visibility_change(unsafe { IsWindowVisible(hwnd) } != 0, should_hide)
            {
                set_visible_without_activation(hwnd, visible);
                if visible {
                    let _ = raise_without_activation(hwnd);
                }
            }
            hidden_by_overlay = should_hide;
            if should_hide {
                thread::sleep(ACTIVE_CHECK_INTERVAL);
                continue;
            }

            let (position, docked) = target_position(bounds, taskbar, tray);
            if (docked || !left_button_down())
                && (bounds.left, bounds.top) != (position.x, position.y)
            {
                let _ = widget::move_strip_for_taskbar(&window, &state, position);
            }

            if window_is_above(taskbar.hwnd, hwnd) {
                let _ = raise_without_activation(hwnd);
            }
            thread::sleep(ACTIVE_CHECK_INTERVAL);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn horizontal_taskbar_keeps_the_strip_inside_and_centred() {
        let position = snapped_position(
            rect(1_700, 1_020, 2_500, 1_060),
            rect(0, 1_040, 1_920, 1_080),
        );
        assert_eq!(position, PhysicalPosition::new(1_116, 1_040));
    }

    #[test]
    fn docked_strip_sits_left_of_the_notification_area() {
        let position = docked_position(rect(0, 0, 160, 40), rect(0, 1_392, 2_560, 1_440), 2_242);
        assert_eq!(position, PhysicalPosition::new(2_078, 1_396));
    }

    #[test]
    fn docked_strip_never_leaves_the_taskbar_start() {
        let position = docked_position(rect(0, 0, 400, 40), rect(0, 1_392, 300, 1_440), 200);
        assert_eq!(position, PhysicalPosition::new(4, 1_396));
    }

    #[test]
    fn vertical_taskbar_preserves_the_long_axis() {
        let position = snapped_position(rect(8, 300, 48, 700), rect(0, 0, 60, 1_080));
        assert_eq!(position, PhysicalPosition::new(10, 300));
    }

    #[test]
    fn an_auto_hidden_sliver_is_not_treated_as_an_exposed_taskbar() {
        assert!(!has_exposed_thickness(
            rect(0, 1_078, 1_920, 1_120),
            rect(0, 0, 1_920, 1_080)
        ));
    }

    #[test]
    fn nearest_taskbar_follows_the_strip_to_another_monitor() {
        let taskbars = [
            Taskbar {
                hwnd: std::ptr::null_mut(),
                bounds: rect(0, 1_040, 1_920, 1_080),
                monitor: rect(0, 0, 1_920, 1_080),
                primary: true,
            },
            Taskbar {
                hwnd: std::ptr::null_mut(),
                bounds: rect(1_920, 1_400, 4_480, 1_440),
                monitor: rect(1_920, 0, 4_480, 1_440),
                primary: false,
            },
        ];
        let selected = nearest_taskbar(&taskbars, rect(2_100, 1_200, 2_900, 1_240)).unwrap();
        assert_eq!(selected.bounds, taskbars[1].bounds);
    }

    fn taskbar(bounds: ScreenRect, primary: bool) -> Taskbar {
        Taskbar {
            hwnd: std::ptr::null_mut(),
            bounds,
            monitor: bounds,
            primary,
        }
    }

    #[test]
    fn dock_candidate_prefers_the_primary_taskbar_over_a_nearer_secondary() {
        let taskbars = [
            taskbar(rect(1_920, 1_400, 4_480, 1_440), false),
            taskbar(rect(0, 1_040, 1_920, 1_080), true),
        ];
        let strip = rect(2_100, 1_200, 2_900, 1_240);
        assert_eq!(
            nearest_taskbar(&taskbars, strip).unwrap().bounds,
            taskbars[0].bounds
        );
        assert_eq!(
            dock_candidate(&taskbars).unwrap().bounds,
            taskbars[1].bounds
        );
    }

    #[test]
    fn dock_candidate_is_none_for_a_vertical_or_missing_primary() {
        let vertical = [
            taskbar(rect(0, 0, 60, 1_080), true),
            taskbar(rect(1_920, 1_040, 3_840, 1_080), false),
        ];
        assert!(dock_candidate(&vertical).is_none());
        let secondary_only = [taskbar(rect(1_920, 1_040, 3_840, 1_080), false)];
        assert!(dock_candidate(&secondary_only).is_none());
    }

    #[test]
    fn explorer_overflow_and_desktop_hosts_are_not_fullscreen_apps() {
        for class in [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "Progman",
            "WorkerW",
            "NotifyIconOverflowWindow",
            "TopLevelWindowForOverflowXamlIsland",
            "XamlExplorerHostIslandWindow",
            "XamlExplorerHostIslandWindow_WASDK",
        ] {
            assert!(is_shell_surface(class), "{class}");
        }
        assert!(!is_shell_surface("Chrome_WidgetWin_1"));
        assert!(!is_shell_surface("Tauri Window"));
    }

    #[test]
    fn pinned_strip_recovers_from_external_hide_and_retries_pending_requests() {
        assert_eq!(overlay_visibility_change(true, false), None);
        // Hidden by Explorer rather than our watcher: show it again.
        assert_eq!(overlay_visibility_change(false, false), Some(true));
        // An asynchronous show that has not completed is retried.
        assert_eq!(overlay_visibility_change(false, false), Some(true));
        assert_eq!(overlay_visibility_change(true, false), None);
        // Real fullscreen / auto-hide still takes precedence, then restores.
        assert_eq!(overlay_visibility_change(true, true), Some(false));
        assert_eq!(overlay_visibility_change(false, true), None);
        assert_eq!(overlay_visibility_change(false, false), Some(true));
    }

    #[test]
    fn fullscreen_on_another_monitor_does_not_hide_the_strip() {
        let primary = rect(0, 0, 1_920, 1_080);
        let secondary = rect(1_920, 0, 4_480, 1_440);
        assert!(!fullscreen_on_strip_monitor(
            secondary, secondary, primary, true
        ));
        assert!(fullscreen_on_strip_monitor(primary, primary, primary, true));
    }

    #[test]
    fn maximized_window_below_the_taskbar_is_not_fullscreen() {
        let monitor = rect(0, 0, 1_920, 1_080);
        assert!(!fullscreen_geometry(monitor, monitor, false));
    }

    #[test]
    fn window_covering_the_monitor_above_the_taskbar_is_fullscreen() {
        let monitor = rect(0, 0, 1_920, 1_080);
        assert!(fullscreen_geometry(monitor, monitor, true));
    }

    #[test]
    fn min_left_picks_the_leftmost_tray_button() {
        let buttons = [rect(-132, 1_633, -45, 1_693), rect(-40, 1_633, -10, 1_693)];
        assert_eq!(min_left(&buttons), Some(-132));
        assert_eq!(min_left(&[]), None);
    }

    #[test]
    fn secondary_anchor_uses_the_clock_or_the_taskbar_edge() {
        let bar = rect(-3_840, 1_633, 0, 1_693);
        assert_eq!(secondary_anchor(bar, Some(-132)), -132);
        assert_eq!(secondary_anchor(bar, None), 0);
        // End to end: the Strip ends DOCK_GAP left of the clock.
        let position = docked_position(rect(0, 0, 300, 40), bar, secondary_anchor(bar, Some(-132)));
        assert_eq!(position, PhysicalPosition::new(-436, 1_643));
    }

    #[test]
    fn reconcile_creates_missing_and_closes_stale_mirrors() {
        assert_eq!(reconcile(&[1, 2], &[]), (vec![1, 2], vec![]));
        assert_eq!(reconcile(&[1, 2], &[2, 3]), (vec![1], vec![3]));
        assert_eq!(reconcile(&[], &[4]), (vec![], vec![4]));
        assert_eq!(reconcile(&[1], &[1]), (vec![], vec![]));
    }

    #[test]
    fn tool_window_style_hides_from_alt_tab_and_all_desktops() {
        let before = 0x40118_isize;
        let after = tool_window_ex_style(before);
        assert_eq!(after & WS_EX_TOOLWINDOW as isize, WS_EX_TOOLWINDOW as isize);
        assert_eq!(after & WS_EX_APPWINDOW as isize, 0);
        // Other bits are untouched and the operation is idempotent.
        assert_eq!(
            after & !(WS_EX_TOOLWINDOW as isize),
            before & !(WS_EX_APPWINDOW as isize)
        );
        assert_eq!(tool_window_ex_style(after), after);
    }

    #[test]
    fn normal_window_style_restores_alt_tab_and_per_desktop_binding() {
        let before = 0x40118_isize;
        let tool = tool_window_ex_style(before);
        let after = normal_window_ex_style(tool);
        assert_eq!(after & WS_EX_TOOLWINDOW as isize, 0);
        assert_eq!(after & WS_EX_APPWINDOW as isize, WS_EX_APPWINDOW as isize);
        assert_eq!(after, before);
        assert_eq!(normal_window_ex_style(after), after);
    }

    #[test]
    fn ordinary_window_above_the_taskbar_is_not_fullscreen() {
        assert!(!fullscreen_geometry(
            rect(100, 100, 1_600, 900),
            rect(0, 0, 1_920, 1_080),
            true
        ));
    }
}
