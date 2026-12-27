#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod battery;
mod icon;

use battery::{Device, Kind};
use icon::LOW;
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex,
    },
    thread,
    time::Duration,
};
use tauri::{
    image::Image,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    webview::PageLoadEvent,
    AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, RunEvent, WebviewUrl,
    WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_notification::NotificationExt;

// A read takes ~30 ms on Windows (one D-Bus call on Linux), and the tray is redrawn only on
// changes, so poll often enough that a disconnected device disappears within 10 s.
const POLL: Duration = Duration::from_secs(10);

fn label(d: &Device, battery: u8) -> String {
    let state = if d.connected { "" } else { " (disconnected)" };
    format!("{}: {battery}%{state}", d.name)
}

/// auto-launch writes `Exec=<path>` unquoted, which is invalid for paths with spaces or `'`.
/// Quote it per the Desktop Entry spec (escape `\`, `"`, `$` and backticks inside double quotes).
#[cfg(target_os = "linux")]
fn quote_exec(desktop: &str) -> String {
    desktop
        .lines()
        .map(|l| match l.strip_prefix("Exec=") {
            Some(cmd) if !cmd.starts_with('"') => {
                let esc = cmd.trim_end().replace('\\', "\\\\").replace('"', "\\\"");
                let esc = esc.replace('$', "\\$").replace('`', "\\`");
                format!("Exec=\"{esc}\"")
            }
            _ => l.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

#[cfg(target_os = "linux")]
fn fix_autostart_file(app: &AppHandle) {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config")));
    let name = app.package_info().name.clone();
    if let Some(path) = dir.map(|d| d.join("autostart").join(format!("{name}.desktop"))) {
        if let Ok(data) = std::fs::read_to_string(&path) {
            let _ = std::fs::write(&path, quote_exec(&data));
        }
    }
}

const MAIN: &str = "main";
/// Menu line and tooltip of the empty battery icon (tray and second taskbar).
const NO_DEVICES: &str = "No devices with battery info";
/// The always-present app icon (logo) carrying the menu.
const APP: &str = "app";

/// Gives every device a unique id, used for its tray icon and its low-battery alert.
/// Two devices with the same name (e.g. identical controllers) get `dev_X` and `dev_X_2`.
fn with_ids(devices: Vec<Device>) -> Vec<(String, Device)> {
    let mut out: Vec<(String, Device)> = Vec::new();
    for d in devices {
        // The id becomes the tray icon file name on Linux; spaces and ":" break some panels.
        let safe: String = d
            .name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let base = format!("dev_{safe}");
        let mut id = base.clone();
        for n in 2.. {
            if !out.iter().any(|(i, _)| *i == id) {
                break;
            }
            id = format!("{base}_{n}");
        }
        out.push((id, d));
    }
    out
}

/// Registered once on the app: a tray's own `on_menu_event` gets every menu click, so with one
/// handler per tray icon a toggle ran once per icon and undid itself.
fn on_menu(app: &AppHandle, id: &str, tx: &mpsc::Sender<()>) {
    match id {
        "refresh" => {
            let _ = tx.send(());
        }
        "autostart" => {
            let al = app.autolaunch();
            let _ = if al.is_enabled().unwrap_or(false) {
                al.disable()
            } else {
                al.enable()
            };
            #[cfg(target_os = "linux")]
            fix_autostart_file(app);
            // The checkbox flipped itself; redraw so it shows the real state if the toggle failed.
            REDRAW.store(true, Ordering::Relaxed);
            let _ = tx.send(());
        }
        "overlay" => {
            set_overlay_on(app, !OVERLAY_ON.load(Ordering::Relaxed));
            place_overlay(app);
        }
        "quit" => app.exit(0),
        _ => {}
    }
}

/// Windows cuts tray tooltips at 127 UTF-16 units (an emoji is 2); cut whole characters instead.
fn tray_tip(tip: &str) -> String {
    let mut units = 0;
    tip.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 127
        })
        .collect()
}

fn show(
    app: &AppHandle,
    id: &str,
    pct: Option<u8>,
    kind: Option<Kind>,
    tip: &str,
) -> tauri::Result<()> {
    let img = Image::new_owned(
        icon::render(pct, kind),
        icon::SIZE as u32,
        icon::SIZE as u32,
    );
    let tip = tray_tip(tip);
    let tray = match app.tray_by_id(id) {
        Some(t) => t,
        None => return create_in_slot(app, id, img, &tip),
    };
    // It may have been hidden when the device went away.
    tray.set_visible(true)?;
    tray.set_icon(Some(img))?;
    tray.set_tooltip(Some(tip))?;
    Ok(())
}

/// Tray ids in the order their icons are created, saved in `trays.txt`; loaded on first use.
/// The flag is false when the file existed but could not be read: then it is never overwritten.
static SLOTS: Mutex<Option<(Vec<String>, bool)>> = Mutex::new(None);

/// Index of `id` in `slots`, appended if new (true when it was).
fn slot_of(slots: &mut Vec<String>, id: &str) -> (usize, bool) {
    match slots.iter().position(|s| s == id) {
        Some(n) => (n, false),
        None => {
            slots.push(id.to_string());
            (slots.len() - 1, true)
        }
    }
}

/// The tray ids to build, in order, so that slot `n` exists: every missing slot up to `n`, with
/// the app icon right after slot 0. `exists` says whether a tray id is already built.
fn build_order(slots: &[String], n: usize, exists: impl Fn(&str) -> bool) -> Vec<&str> {
    let mut out = Vec::new();
    for (i, s) in slots[..=n].iter().enumerate() {
        if !exists(s) {
            out.push(s.as_str());
        }
        if i == 0 && !exists(APP) {
            out.push(APP);
        }
    }
    out
}

/// Windows keys "show on taskbar" on exe path + icon number, and tray-icon numbers icons in
/// creation order. So icons are always created in the saved slot order (earlier slots not shown
/// yet become hidden placeholders) and each device keeps its number and setting across restarts.
/// shortcut: the list only grows, so every device ever seen before `id` gets a hidden icon;
/// add a way to forget devices if that list ever gets long.
fn create_in_slot(app: &AppHandle, id: &str, img: Image<'static>, tip: &str) -> tauri::Result<()> {
    let file = config_file(app, "trays.txt");
    let mut guard = SLOTS.lock().unwrap();
    let (slots, save) =
        guard.get_or_insert_with(|| match file.as_ref().map(std::fs::read_to_string) {
            Some(Ok(s)) => (s.lines().map(String::from).collect(), true),
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => (vec![], true),
            // Locked (e.g. by antivirus at login) or bad bytes: overwriting it would lose the order.
            _ => (vec![], false),
        });
    let (n, new) = slot_of(slots, id);
    if let (true, true, Some(p)) = (new, *save, &file) {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, slots.join("\n"));
    }
    for s in build_order(slots, n, |s| app.tray_by_id(s).is_some()) {
        let b = TrayIconBuilder::with_id(s);
        if s == APP {
            // The app's own icon, carrying the menu; Windows puts it behind the ^.
            let mut b = b.tooltip("Bluebatt");
            if let Some(i) = app.default_window_icon() {
                b = b.icon(i.clone());
            }
            b.build(app)?;
            continue;
        }
        if s == id {
            // Built with its picture: before the taskbar exists (at login) updates fail, and
            // tray-icon re-adds the icon from what it was built with once the taskbar appears.
            b.icon(img.clone()).tooltip(tip).build(app)?;
        } else {
            b.build(app)?.set_visible(false)?;
        }
        // Windows puts a new tray icon left of the others; a hidden one keeps its slot.
        // Only after a successful build, or a retry would list the id twice.
        ORDER.lock().unwrap().insert(0, s.to_string());
    }
    Ok(())
}

/// One tray icon per device with a battery value; an empty battery icon when there is none.
fn update_tray(app: &AppHandle, devices: Vec<(String, Device)>) {
    let app2 = app.clone();
    // Tray and menu objects must be created on the main thread.
    let _ = app.run_on_main_thread(move || {
        if update_tray_main(&app2, &devices).is_err() {
            // E.g. no taskbar yet at login: the poller draws again next time.
            REDRAW.store(true, Ordering::Relaxed);
        }
    });
}

/// Set when a redraw failed or must happen even though no device changed.
static REDRAW: AtomicBool = AtomicBool::new(false);

fn update_tray_main(app: &AppHandle, devices: &[(String, Device)]) -> tauri::Result<()> {
    // Devices without a battery value (disconnected, or reporting nothing) get no icon or line.
    let devices: Vec<(&String, &Device, u8)> = devices
        .iter()
        .filter_map(|(id, d)| Some((id, d, d.battery?)))
        .collect();

    let menu = Menu::new(app)?;
    for (_, d, b) in &devices {
        menu.append(&MenuItem::new(app, label(d, *b), false, None::<&str>)?)?;
    }
    if devices.is_empty() {
        menu.append(&MenuItem::new(app, NO_DEVICES, false, None::<&str>)?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    let on = app.autolaunch().is_enabled().unwrap_or(false);
    menu.append(&CheckMenuItem::with_id(
        app,
        "autostart",
        "Start with system",
        true,
        on,
        None::<&str>,
    )?)?;
    menu.append(&CheckMenuItem::with_id(
        app,
        "overlay",
        "Show on second taskbar",
        true,
        OVERLAY_ON.load(Ordering::Relaxed),
        None::<&str>,
    )?)?;
    menu.append(&MenuItem::with_id(
        app,
        "refresh",
        "Refresh now",
        true,
        None::<&str>,
    )?)?;
    menu.append(&MenuItem::with_id(
        app,
        "quit",
        "Quit Bluebatt",
        true,
        None::<&str>,
    )?)?;

    let mut keep: Vec<String> = Vec::new();
    if devices.is_empty() {
        show(app, MAIN, None, None, NO_DEVICES)?;
        keep.push(MAIN.to_string());
    }
    for (id, d, b) in &devices {
        show(app, id, Some(*b), d.kind, &label(d, *b))?;
        keep.push(id.to_string());
    }
    // Made by `create_in_slot` with the first battery icon.
    if let Some(t) = app.tray_by_id(APP) {
        t.set_menu(Some(menu.clone()))?;
    }
    // Hide icons that were shown last time but not now. Hidden, not removed: Windows remembers
    // "always show" per icon number, and a re-created icon would get a new number and be hidden
    // behind the ^ arrow again when the device comes back.
    let before = std::mem::replace(&mut *SHOWN.lock().unwrap(), keep.clone());
    for id in before.iter().filter(|id| !keep.contains(id)) {
        if let Some(t) = app.tray_by_id(id) {
            let _ = t.set_visible(false);
        }
    }
    update_overlay(app, &devices);
    Ok(())
}

static SHOWN: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Tray ids, newest created first: the order Windows shows them in, copied on the second taskbar.
static ORDER: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Windows shows tray icons only on the main taskbar. "Show on second taskbar" draws the same
/// icons in a see-through always-on-top window pinned to the second monitor's taskbar.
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

static OVERLAY_ON: AtomicBool = AtomicBool::new(false);
/// Latest `render(...)` call for the overlay and its icon count, replayed when the page loads.
static OVERLAY_JS: Mutex<(String, usize)> = Mutex::new((String::new(), 1));

fn overlay_size(icons: usize) -> LogicalSize<f64> {
    LogicalSize::new(icons.max(1) as f64 * SLOT, SLOT)
}

/// A file in the app config dir.
fn config_file(app: &AppHandle, name: &str) -> Option<std::path::PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join(name))
}

/// "1" when the option is on.
fn state_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    config_file(app, "overlay.txt")
}

fn load_overlay_on(app: &AppHandle) -> bool {
    state_file(app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|s| s.starts_with('1'))
}

fn set_overlay_on(app: &AppHandle, on: bool) {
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
    monitors
        .iter()
        .filter(|m| m.position() != main.position() && !fullscreen_on(m))
        .find_map(|m| {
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
        })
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
fn place_overlay(app: &AppHandle) {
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
fn overlay_loop(app: AppHandle) {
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

fn update_overlay(app: &AppHandle, devices: &[(&String, &Device, u8)]) {
    let icons = overlay_icons(&ORDER.lock().unwrap(), devices);
    let js = format!("render({})", serde_json::to_string(&icons).unwrap());
    *OVERLAY_JS.lock().unwrap() = (js.clone(), icons.len());
    if let Some(w) = app.get_webview_window(OVERLAY) {
        let _ = w.eval(&js);
    }
    place_overlay(app);
}

/// Alert texts for devices that just dropped below LOW: once per drop, re-armed when the
/// device is back at LOW or above. A disconnected device's value may be stale: it counts as none.
fn low_alerts(devices: &[(String, Device)], notified: &mut HashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for (id, d) in devices {
        match d.battery.filter(|_| d.connected) {
            Some(b) if b < LOW => {
                if notified.insert(id.clone()) {
                    out.push(format!("{} is at {b}%", d.name));
                }
            }
            Some(_) => {
                notified.remove(id);
            }
            None => {}
        }
    }
    out
}

fn main() {
    let (tx, rx) = mpsc::channel::<()>();

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .on_menu_event(move |app, event| on_menu(app, event.id.as_ref(), &tx))
        .setup(move |app| {
            let handle = app.handle().clone();
            // Give Quit/Refresh a menu before the first (possibly slow) poll finishes.
            update_tray(&handle, vec![]);
            OVERLAY_ON.store(load_overlay_on(&handle), Ordering::Relaxed);
            overlay_loop(handle.clone());
            thread::spawn(move || {
                battery::init_thread();
                let mut notified = HashSet::new();
                let mut last = None;
                loop {
                    let devices = with_ids(battery::read_devices());
                    // Redrawing writes icon files on Linux and makes some panels flicker; skip it
                    // when nothing changed.
                    if REDRAW.swap(false, Ordering::Relaxed) {
                        last = None;
                    }
                    if last.as_ref() != Some(&devices) {
                        update_tray(&handle, devices.clone());
                        last = Some(devices.clone());
                    }
                    for body in low_alerts(&devices, &mut notified) {
                        let _ = handle
                            .notification()
                            .builder()
                            .title("Low battery")
                            .body(body)
                            .show();
                    }
                    // Wakes early on "Refresh now"; a closed channel just means we sleep the full interval.
                    if let Err(mpsc::RecvTimeoutError::Disconnected) = rx.recv_timeout(POLL) {
                        thread::sleep(POLL);
                    }
                    while rx.try_recv().is_ok() {}
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build Bluebatt")
        .run(|_, event| {
            // Tray app: keep running with no (visible) window unless Quit asked for an exit code.
            if let RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        });
}

#[cfg(test)]
mod id_tests {
    use super::{with_ids, Device};

    #[test]
    fn same_named_devices_get_separate_ids() {
        let d = |name: &str| Device {
            name: name.into(),
            battery: Some(10),
            connected: true,
            kind: None,
        };
        let ids: Vec<String> = with_ids(vec![d("Dual Sense"), d("Mouse"), d("Dual Sense")])
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, ["dev_Dual_Sense", "dev_Mouse", "dev_Dual_Sense_2"]);
    }

    #[test]
    fn slots_keep_first_seen_order() {
        use super::slot_of;
        let mut s = vec!["dev_A".to_string()];
        assert_eq!(slot_of(&mut s, "dev_B"), (1, true));
        assert_eq!(slot_of(&mut s, "dev_A"), (0, false));
        assert_eq!(slot_of(&mut s, "dev_B"), (1, false));
        assert_eq!(s, ["dev_A", "dev_B"]);
    }

    /// Windows ties "show on taskbar" to creation order: one shifted icon moves every setting.
    #[test]
    fn icons_built_in_slot_order_with_app_after_first() {
        use super::build_order;
        let slots = ["main", "dev_A", "dev_B"].map(String::from);
        assert_eq!(
            build_order(&slots, 2, |_| false),
            ["main", "app", "dev_A", "dev_B"]
        );
        assert_eq!(build_order(&slots, 0, |_| false), ["main", "app"]);
        // Already built ones are skipped; earlier missing slots become placeholders.
        let built = |s: &str| s == "main" || s == "app";
        assert_eq!(build_order(&slots, 2, built), ["dev_A", "dev_B"]);
        assert_eq!(build_order(&slots, 1, built), ["dev_A"]);
    }

    #[test]
    fn tooltip_fits_windows_limit() {
        use super::tray_tip;
        assert_eq!(tray_tip("Pad: 50%"), "Pad: 50%");
        assert_eq!(tray_tip(&"a".repeat(200)).len(), 127);
        // 63 emoji = 126 units; a 64th would make 128.
        assert_eq!(tray_tip(&"🎮".repeat(70)).chars().count(), 63);
    }

    #[test]
    fn low_alert_once_per_drop() {
        use super::low_alerts;
        let mut notified = Default::default();
        let mut at_conn = |battery, connected| {
            let d = Device {
                name: "Pad".into(),
                battery,
                connected,
                kind: None,
            };
            low_alerts(&[("dev_Pad".into(), d)], &mut notified).len()
        };
        assert_eq!(at_conn(Some(10), false), 0); // switched off: stale value, no alert
        let mut at = |battery| at_conn(battery, true);
        assert_eq!(at(Some(14)), 1);
        assert_eq!(at(Some(14)), 0); // already told
        assert_eq!(at(None), 0); // no value for a while: changes nothing
        assert_eq!(at(Some(10)), 0);
        assert_eq!(at(Some(15)), 0); // recovered: re-arms
        assert_eq!(at(Some(14)), 1);
    }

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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::quote_exec;

    #[test]
    fn quotes_exec_with_apostrophe_and_spaces() {
        let input = "[Desktop Entry]\nName=Bluebatt\nExec=/home/leo/Leo's projects/bluebatt \n";
        let want = "[Desktop Entry]\nName=Bluebatt\nExec=\"/home/leo/Leo's projects/bluebatt\"\n";
        assert_eq!(quote_exec(input), want);
        // Already quoted: left alone.
        assert_eq!(quote_exec(want), want);
    }
}
