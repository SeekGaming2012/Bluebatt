//! "Show on second taskbar": Windows shows tray icons only on the main taskbar, so this draws the
//! same icons in a see-through always-on-top window pinned to the second monitor's taskbar.

use crate::{icon, label, Device, NO_DEVICES, ORDER};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::Duration,
};
use tauri::{
    webview::PageLoadEvent, AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize,
    WebviewUrl, WebviewWindowBuilder, WindowEvent,
};

const OVERLAY: &str = "overlay";
/// Like the tray at 100% scale: 16 px icons in 32 px slots (sizes also in src/index.html).
const SLOT: f64 = 32.0;
/// Room left for the clock at the right end of a secondary taskbar, plus a 12 px gap before it.
/// shortcut: measured on Windows 11 at 100% with the default clock; a wider clock would overlap.
const CLOCK_WIDTH: f64 = 108.0;
/// Extra room when the clock shows seconds (":27" made it ~18 px wider at 100%).
const SECONDS_WIDTH: f64 = 24.0;

/// "Show seconds in system tray clock" (Settings > Personalization > Taskbar).
#[cfg(windows)]
fn clock_shows_seconds() -> bool {
    use windows::{
        core::w,
        Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
    };
    let mut v = 0u32;
    let mut n = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced"),
            w!("ShowSecondsInSystemClock"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as _),
            Some(&mut n),
        )
    };
    r.is_ok() && v != 0
}

#[cfg(not(windows))]
fn clock_shows_seconds() -> bool {
    false
}

pub(crate) static OVERLAY_ON: AtomicBool = AtomicBool::new(false);
/// Latest `render(...)` call for the overlay and its icon count, replayed when the page loads.
static OVERLAY_JS: Mutex<(String, usize)> = Mutex::new((String::new(), 1));

fn overlay_size(icons: usize) -> LogicalSize<f64> {
    LogicalSize::new(icons.max(1) as f64 * SLOT, SLOT)
}

/// "1" when the option is on, in the app config dir.
fn state_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("overlay.txt"))
}

pub(crate) fn load_overlay_on(app: &AppHandle) -> bool {
    state_file(app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|s| s.starts_with('1'))
}

pub(crate) fn set_overlay_on(app: &AppHandle, on: bool) {
    OVERLAY_ON.store(on, Ordering::Relaxed);
    if let Some(p) = state_file(app) {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, if on { "1" } else { "0" });
    }
}

fn overlay_window(app: &AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    if let Some(w) = app.get_webview_window(OVERLAY) {
        return Ok(w);
    }
    let w = WebviewWindowBuilder::new(app, OVERLAY, WebviewUrl::default())
        .title("Bluebatt")
        .inner_size(SLOT, SLOT)
        // Without a minimum, Windows keeps the window at least ~136 px wide.
        .min_inner_size(SLOT, SLOT)
        .decorations(false)
        .shadow(false)
        .transparent(true)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .visible(false)
        .on_page_load(|w, p| {
            if p.event() == PageLoadEvent::Finished {
                let _ = w.eval(&OVERLAY_JS.lock().unwrap().0);
            }
        })
        .build()?;
    // Ignore Alt+F4: only the tray option shows or hides it.
    w.on_window_event(|e| {
        if let WindowEvent::CloseRequested { api, .. } = e {
            api.prevent_close();
        }
    });
    Ok(w)
}

/// Position and size for `icons` icons at the right end of the first non-main monitor's
/// taskbar, left of its clock. None with one monitor, when that taskbar is not at the bottom,
/// or while something is fullscreen there (Windows hides the taskbar then).
fn taskbar_spot(
    app: &AppHandle,
    icons: usize,
) -> Option<(PhysicalPosition<i32>, PhysicalSize<i32>)> {
    let main = app.primary_monitor().ok()??;
    let monitors = app.available_monitors().ok()?;
    let clock = CLOCK_WIDTH
        + if clock_shows_seconds() {
            SECONDS_WIDTH
        } else {
            0.0
        };
    // Hide rather than move on to a third monitor while this one is fullscreen.
    let m = monitors.iter().find(|m| m.position() != main.position())?;
    if fullscreen_on(m) {
        return None;
    }
    let work = m.work_area();
    let work_bottom = work.position.y + work.size.height as i32;
    spot_in_taskbar(
        *m.position(),
        *m.size(),
        work_bottom,
        m.scale_factor(),
        clock,
        icons,
    )
}

/// The geometry behind `taskbar_spot`, in physical pixels. The taskbar is the strip between
/// the work area's bottom and the monitor's bottom.
fn spot_in_taskbar(
    pos: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    work_bottom: i32,
    scale: f64,
    clock: f64,
    icons: usize,
) -> Option<(PhysicalPosition<i32>, PhysicalSize<i32>)> {
    let bar_height = pos.y + size.height as i32 - work_bottom;
    let panel = overlay_size(icons).to_physical::<i32>(scale);
    if bar_height < panel.height {
        return None;
    }
    let clock = (clock * scale) as i32;
    let x = pos.x + size.width as i32 - clock - panel.width;
    let y = work_bottom + (bar_height - panel.height) / 2;
    Some((PhysicalPosition::new(x, y), panel))
}

/// True when a window filling exactly this monitor (a fullscreen video or game) is above its
/// taskbar, focused or not: a fullscreen video on the second monitor while you work on the main
/// one still covers that taskbar. Maximized windows stop at the taskbar and the desktop spans all
/// monitors, so neither counts.
#[cfg(windows)]
fn fullscreen_on(m: &tauri::Monitor) -> bool {
    use windows::{
        core::BOOL,
        Win32::{
            Foundation::{HWND, LPARAM, RECT},
            Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
            UI::WindowsAndMessaging::{
                EnumWindows, GetClassNameW, GetWindowRect, GetWindowThreadProcessId,
                IsWindowVisible,
            },
        },
    };
    struct Scan {
        mon: (i32, i32, i32, i32),
        pid: u32,
        full: bool,
    }
    // EnumWindows goes from the top of the Z-order down; returning false stops it.
    unsafe extern "system" fn visit(h: HWND, l: LPARAM) -> BOOL {
        let s = &mut *(l.0 as *mut Scan);
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        // Cloaked = hidden by DWM though "visible" (other virtual desktop, suspended UWP app).
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as _, 4);
        let mut r = RECT::default();
        if !IsWindowVisible(h).as_bool()
            || cloaked != 0
            || pid == s.pid
            || GetWindowRect(h, &mut r).is_err()
        {
            return true.into();
        }
        let (x0, y0, x1, y1) = s.mon;
        if (r.left, r.top, r.right, r.bottom) == s.mon {
            s.full = true;
            return false.into();
        }
        let mut class = [0u16; 32];
        let n = GetClassNameW(h, &mut class) as usize;
        let on_mon = r.left >= x0 && r.right <= x1 && r.top >= y0 && r.bottom <= y1;
        // Reached this monitor's taskbar first: it is on top, nothing covers it.
        let taskbar = String::from_utf16_lossy(&class[..n]) == "Shell_SecondaryTrayWnd";
        (!(taskbar && on_mon)).into()
    }
    let (p, sz) = (m.position(), m.size());
    let mut s = Scan {
        mon: (p.x, p.y, p.x + sz.width as i32, p.y + sz.height as i32),
        pid: std::process::id(),
        full: false,
    };
    // Err only means the scan stopped early.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&mut s as *mut Scan as isize)) };
    s.full
}

#[cfg(not(windows))]
fn fullscreen_on(_: &tauri::Monitor) -> bool {
    false
}

/// Shows the panel in the second taskbar when the option is on and that taskbar exists,
/// otherwise hides it. Cheap when nothing changed.
pub(crate) fn place_overlay(app: &AppHandle) {
    let icons = OVERLAY_JS.lock().unwrap().1;
    let spot = OVERLAY_ON
        .load(Ordering::Relaxed)
        .then(|| taskbar_spot(app, icons))
        .flatten();
    let Some((pos, size)) = spot else {
        if let Some(w) = app.get_webview_window(OVERLAY) {
            let _ = w.hide();
        }
        return;
    };
    let Ok(w) = overlay_window(app) else {
        return;
    };
    if w.inner_size().ok() != Some(size.cast()) {
        let _ = w.set_size(size);
    }
    if w.outer_position().ok() != Some(pos) {
        let _ = w.set_position(pos);
    }
    if !w.is_visible().unwrap_or(false) {
        let _ = w.show();
    }
    raise(&w);
}

/// Clicking a taskbar puts it above other always-on-top windows; re-raise without taking focus.
/// Tauri only re-stacks when the flag changes, and toggling it off/on made the icons flash.
#[cfg(windows)]
fn raise(w: &tauri::WebviewWindow) {
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        },
    };
    let Ok(h) = w.hwnd() else { return };
    // Tauri's HWND may come from another `windows` version; same pointer.
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    let _ = unsafe { SetWindowPos(HWND(h.0), Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
}

#[cfg(not(windows))]
fn raise(_: &tauri::WebviewWindow) {}

/// Every second: follow monitor and taskbar changes and stay above the taskbar.
/// On the main thread, like every other `place_overlay` call, so the window is never created twice.
pub(crate) fn overlay_loop(app: AppHandle) {
    thread::spawn(move || loop {
        let a = app.clone();
        let _ = app.run_on_main_thread(move || place_overlay(&a));
        thread::sleep(Duration::from_secs(1));
    });
}

/// Same icons and tooltips as the tray, in the tray's order (`order`, newest first).
fn overlay_icons(order: &[String], devices: &[(&String, &Device, u8)]) -> Vec<(String, Vec<u8>)> {
    let mut icons: Vec<(String, Vec<u8>)> = order
        .iter()
        .filter_map(|id| devices.iter().find(|(i, _, _)| *i == id))
        .map(|(_, d, b)| (label(d, *b), icon::render(Some(*b), d.kind)))
        .collect();
    if icons.is_empty() {
        icons.push((NO_DEVICES.into(), icon::render(None, None)));
    }
    icons
}

pub(crate) fn update_overlay(app: &AppHandle, devices: &[(&String, &Device, u8)]) {
    let icons = overlay_icons(&ORDER.lock().unwrap(), devices);
    let js = format!("render({})", serde_json::to_string(&icons).unwrap());
    *OVERLAY_JS.lock().unwrap() = (js.clone(), icons.len());
    if let Some(w) = app.get_webview_window(OVERLAY) {
        let _ = w.eval(&js);
    }
    place_overlay(app);
}

#[cfg(test)]
mod tests {
    use crate::Device;

    #[test]
    fn overlay_follows_tray_order() {
        use super::{overlay_icons, NO_DEVICES};
        let d = |name: &str| Device {
            name: name.into(),
            battery: Some(50),
            connected: true,
            kind: None,
        };
        let (a, b, c) = (d("Pad"), d("Mouse"), d("Keys"));
        let ids = ["dev_Pad", "dev_Mouse", "dev_Keys"].map(String::from);
        let devices = [(&ids[0], &a, 50), (&ids[1], &b, 50), (&ids[2], &c, 50)];
        // Tray order: Keys newest (left), then Pad, then Mouse; Gone is hidden.
        let order = ["dev_Keys", "dev_Gone", "dev_Pad", "dev_Mouse"].map(String::from);
        let tips: Vec<String> = overlay_icons(&order, &devices)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert_eq!(tips, ["Keys: 50%", "Pad: 50%", "Mouse: 50%"]);
        // Nothing to show: one empty icon.
        assert_eq!(overlay_icons(&order, &[])[0].0, NO_DEVICES);
    }

    #[test]
    fn second_taskbar_spot() {
        use super::spot_in_taskbar;
        use tauri::{PhysicalPosition as P, PhysicalSize as S};
        // Leo's setup: second monitor left of the main one, 1080p, 48 px taskbar at the bottom.
        let left = P::new(-1920, 0);
        let hd = S::new(1920, 1080);
        // 2 icons = 64x32, right edge 96 px (clock) from the monitor edge, centred in the bar.
        assert_eq!(
            spot_in_taskbar(left, hd, 1032, 1.0, 96.0, 2),
            Some((P::new(-160, 1040), S::new(64, 32)))
        );
        // No devices still shows one (empty) icon.
        assert_eq!(
            spot_in_taskbar(left, hd, 1032, 1.0, 96.0, 0),
            Some((P::new(-128, 1040), S::new(32, 32)))
        );
        // 150% scale: everything 1.5x (72 px taskbar).
        assert_eq!(
            spot_in_taskbar(P::new(1920, 0), hd, 1008, 1.5, 96.0, 1),
            Some((P::new(1920 + 1920 - 144 - 48, 1020), S::new(48, 48)))
        );
        // Clock with seconds: 24 px more room.
        assert_eq!(
            spot_in_taskbar(left, hd, 1032, 1.0, 120.0, 1),
            Some((P::new(-152, 1040), S::new(32, 32)))
        );
        // Taskbar hidden, on top or on a side: no bottom strip, so no spot.
        assert_eq!(spot_in_taskbar(left, hd, 1080, 1.0, 96.0, 2), None);
    }
}
