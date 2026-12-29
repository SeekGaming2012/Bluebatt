#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod battery;
mod icon;

use battery::{Device, Kind};
use icon::LOW;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{
    image::Image,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{TrayIcon, TrayIconBuilder},
    webview::PageLoadEvent,
    AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, RunEvent, WebviewUrl,
    WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_notification::NotificationExt;

// A read takes ~30 ms on Windows (one D-Bus call on Linux), and the tray is redrawn only on
// changes, so poll often enough that an icon goes and comes back within 10 s of its device.
const POLL: Duration = Duration::from_secs(10);

fn label(d: &Device, battery: u8) -> String {
    format!("{}: {battery}%", d.name)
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
            place_overlay(app, false);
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
    on_icon(&tray, || {
        // It may have been hidden when the device went away.
        tray.set_visible(true)?;
        tray.set_icon(Some(img.clone()))?;
        tray.set_tooltip(Some(&tip))
    })
}

/// Changes a tray icon; if the tray refuses, adds the icon again and tries once more.
fn on_icon(tray: &TrayIcon, change: impl Fn() -> tauri::Result<()>) -> tauri::Result<()> {
    change().or_else(|_| {
        add_again(tray);
        // That can bring Explorer's taskbar to the front, which accepts the other icons even if
        // Smooth would not: the next poll looks again.
        REDRAW.store(true, Ordering::Relaxed);
        change()
    })
}

/// Has a tray icon register itself again, as programs do for a new taskbar. Smooth refuses changes
/// to icons it did not see being added: Explorer's hidden taskbar gets in front of it for up to 2 s,
/// e.g. while Bluebatt starts, and icons added then go there.
#[cfg(windows)]
fn add_again(tray: &TrayIcon) {
    use windows::{
        core::w,
        Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{RegisterWindowMessageW, SendMessageW},
        },
    };
    if let Ok(h) = tray.with_inner_tray_icon(|t| t.window_handle() as isize) {
        unsafe {
            let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
            SendMessageW(HWND(h as _), msg, None, None);
        }
    }
}

#[cfg(not(windows))]
fn add_again(_: &TrayIcon) {}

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
        let _ = replace_file(p, &slots.join("\n"));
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
        // One "&" underlines the next letter in a menu, two show an "&".
        let line = label(d, *b).replace('&', "&&");
        menu.append(&MenuItem::new(app, line, false, None::<&str>)?)?;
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
        "Show on second / custom taskbar",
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

    // Hide the icons that have nothing to show. Hidden, not removed: Windows remembers "always
    // show" per icon number, and a re-created icon would get a new number and be hidden behind the
    // ^ arrow again when the device comes back.
    // An icon that goes or comes puts Explorer's taskbar in front within milliseconds, and Smooth
    // misses what follows: so hide first, and all of them every time.
    for id in ORDER.lock().unwrap().iter() {
        let used = match id.as_str() {
            MAIN => devices.is_empty(),
            _ => devices.iter().any(|(i, ..)| *i == id),
        };
        if let (false, Some(t)) = (used, app.tray_by_id(id)) {
            let _ = t.set_visible(false);
        }
    }
    // An icon that fails must not hold up the others or the overlay.
    let mut done = Ok(());
    if devices.is_empty() {
        done = done.and(show(app, MAIN, None, None, NO_DEVICES));
    }
    for (id, d, b) in &devices {
        done = done.and(show(app, id, Some(*b), d.kind, &label(d, *b)));
    }
    // Made by `create_in_slot` with the first battery icon.
    if let Some(t) = app.tray_by_id(APP) {
        done = done.and(t.set_menu(Some(menu.clone())));
        // Nothing new, but it finds out whether the tray knows the icon with the menu.
        done = done.and(on_icon(&t, || t.set_tooltip(Some("Bluebatt"))));
    }
    update_overlay(app, &devices);
    done
}

/// Tray ids, newest created first: the order Windows shows them in, copied on the second taskbar.
static ORDER: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Windows shows tray icons only on the main taskbar. "Show on second / custom taskbar" draws the
/// same icons in a see-through always-on-top window pinned to the second monitor's taskbar.
const OVERLAY: &str = "overlay";
/// Smooth (https://github.com/fursonek/smooth) replaces the taskbar and tucks tray icons away. The
/// same option then adds the devices as one more island at the end of its bar (src/island.html), on
/// the main (true) and the first other monitor.
const ISLANDS: [(&str, bool); 2] = [("island-main", true), ("island-second", false)];
/// Measures of Smooth 0.6 in its units (pixels at 100%): the strip its bar reserves, the middle of
/// the islands from the edge of the screen, and the gap between them.
const STRIP: f64 = 58.0;
const MIDDLE: f64 = 31.0;
const ISLAND_GAP: f64 = 8.0;
/// Height of an island window in those units: the strip and room for the shadow below it.
const ISLAND_WINDOW: f64 = 100.0;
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
/// Whether a custom bar replaced the taskbar. None: not known yet, so nothing is shown.
static CUSTOM_BAR: Mutex<Option<bool>> = Mutex::new(None);
/// Latest `place(...)` call of each island window; it runs again only when it changed.
static PLACED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
static WAKE: OnceLock<mpsc::Sender<()>> = OnceLock::new();

/// Makes `overlay_loop` look right away instead of at the next second.
fn wake() {
    if let Some(tx) = WAKE.get() {
        let _ = tx.send(());
    }
}

fn overlay_size(icons: usize) -> LogicalSize<f64> {
    LogicalSize::new(icons.max(1) as f64 * SLOT, SLOT)
}

/// A file in the app config dir; makes that dir if it is missing.
fn config_file(app: &AppHandle, name: &str) -> Option<std::path::PathBuf> {
    let dir = app.path().app_config_dir().ok()?;
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join(name))
}

/// Replaces a file whole or not at all: a full disk or a power cut must not leave it empty.
fn replace_file(path: &std::path::Path, data: &str) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(data.as_bytes())?;
    // On the disk before the real name points to it.
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

/// `overlay.txt` holds "1" when the option is on.
fn load_overlay_on(app: &AppHandle) -> bool {
    config_file(app, "overlay.txt")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|s| s.starts_with('1'))
}

fn set_overlay_on(app: &AppHandle, on: bool) {
    OVERLAY_ON.store(on, Ordering::Relaxed);
    if let Some(p) = config_file(app, "overlay.txt") {
        let _ = replace_file(&p, if on { "1" } else { "0" });
    }
}

fn overlay_window(app: &AppHandle, label: &str, page: &str) -> tauri::Result<tauri::WebviewWindow> {
    if let Some(w) = app.get_webview_window(label) {
        return Ok(w);
    }
    let w = WebviewWindowBuilder::new(app, label, WebviewUrl::App(page.into()))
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
                PLACED.lock().unwrap().remove(w.label());
                // Not `place_overlay` itself: this can run while the next window is being built,
                // which would then be built twice.
                wake();
            }
        })
        .build()?;
    // An island window is much larger than its island: clicks go to what is below.
    w.set_ignore_cursor_events(label != OVERLAY)?;
    // Ignore Alt+F4: only the tray option shows or hides it.
    w.on_window_event(|e| {
        if let WindowEvent::CloseRequested { api, .. } = e {
            api.prevent_close();
        }
    });
    Ok(w)
}

/// True when a custom bar replaced the taskbar: Explorer's own one still exists but is hidden.
/// Mods that only restyle Explorer's taskbar keep it visible and work like the normal one.
#[cfg(windows)]
fn custom_bar() -> bool {
    use windows::{
        core::w,
        Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{
                FindWindowExW, GetShellWindow, GetWindowThreadProcessId, IsWindowVisible,
            },
        },
    };
    let pid = |h: HWND| {
        let mut p = 0;
        unsafe { GetWindowThreadProcessId(h, Some(&mut p)) };
        p
    };
    // The desktop belongs to Explorer; custom bars open a "Shell_TrayWnd" of their own.
    let explorer = pid(unsafe { GetShellWindow() });
    let mut after = None;
    while let Ok(h) = unsafe { FindWindowExW(None, after, w!("Shell_TrayWnd"), None) } {
        if pid(h) == explorer {
            return !unsafe { IsWindowVisible(h) }.as_bool();
        }
        after = Some(h);
    }
    false
}

#[cfg(not(windows))]
fn custom_bar() -> bool {
    false
}

/// The main monitor, or the first other one.
fn monitor(app: &AppHandle, main: bool) -> Option<tauri::Monitor> {
    let primary = app.primary_monitor().ok()??;
    let mut all = app.available_monitors().ok()?.into_iter();
    all.find(|m| (m.position() == primary.position()) == main)
}

/// Position and size for `icons` icons at the right end of the first non-main monitor's
/// taskbar, left of its clock. None with one monitor, when that taskbar is not at the bottom,
/// or while something is fullscreen there (Windows hides the taskbar then; the panel hides too
/// instead of moving to a third monitor).
fn taskbar_spot(
    app: &AppHandle,
    icons: usize,
) -> Option<(PhysicalPosition<i32>, PhysicalSize<i32>)> {
    let m = monitor(app, false)?;
    if fullscreen_on(&m) {
        return None;
    }
    let clock = CLOCK_WIDTH
        + if clock_shows_seconds() {
            SECONDS_WIDTH
        } else {
            0.0
        };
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

/// Place of an island window and the `place(...)` call for its page. None while there is no bar to
/// join. `calm`: the bar has not moved for a second, so its colour can be read off the screen.
fn island_spot(
    app: &AppHandle,
    on_main: bool,
    calm: bool,
) -> Option<(PhysicalPosition<i32>, PhysicalSize<i32>, String)> {
    let m = monitor(app, on_main)?;
    let work = m.work_area();
    let work = (work.position.y, work.position.y + work.size.height as i32);
    let (pos, size, middle) = island_window(*m.position(), *m.size(), work)?;
    let unit = size.height as f64 / ISLAND_WINDOW;
    let (x, color) = match smooth_row(&m, pos.y + (middle * unit) as i32, unit, calm) {
        Some(row) => {
            let (end, color) = row?;
            (Some((end - pos.x) as f64 / unit + ISLAND_GAP), color)
        }
        // Another custom bar: the page takes the right end of its strip.
        None if fullscreen_on(&m) => return None,
        None => (None, None),
    };
    let args = serde_json::to_string(&(x, middle, color)).unwrap();
    Some((pos, size, format!("place(...{args})")))
}

/// An island window lies along the top or bottom edge, wherever the bar reserves its strip (between
/// the work area, `work`: its top and bottom, and the monitor's edge); the strip's height gives the
/// scale. Also returns the middle of the islands from the window's top, in units.
/// None without a strip: the bar hides itself.
fn island_window(
    pos: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    work: (i32, i32),
) -> Option<(PhysicalPosition<i32>, PhysicalSize<i32>, f64)> {
    let bottom = pos.y + size.height as i32;
    let (above, below) = (work.0 - pos.y, bottom - work.1);
    let strip = above.max(below);
    if strip <= 0 {
        return None;
    }
    let height = (strip as f64 / STRIP * ISLAND_WINDOW).round() as i32;
    let (y, middle) = if above > below {
        (pos.y, MIDDLE)
    } else {
        (bottom - height, ISLAND_WINDOW - MIDDLE)
    };
    let size = PhysicalSize::new(size.width as i32, height);
    Some((PhysicalPosition::new(pos.x, y), size, middle))
}

/// Smooth's row of islands on this monitor: where it ends, and its colour there (only when `calm`
/// and the pointer, which lights islands up, is elsewhere). `y` is the middle of the row on the
/// screen. None: Smooth is not running. Some(None): no row here now, e.g. behind a fullscreen app.
#[cfg(windows)]
#[allow(clippy::type_complexity)]
fn smooth_row(
    m: &tauri::Monitor,
    y: i32,
    unit: f64,
    calm: bool,
) -> Option<Option<(i32, Option<[u8; 3]>)>> {
    use windows::{
        core::w,
        Win32::{
            Foundation::{POINT, RECT},
            Graphics::Gdi::{GetDC, GetPixel, PtInRect, ReleaseDC, CLR_INVALID},
            UI::WindowsAndMessaging::{
                FindWindowExW, GetCursorPos, GetWindowRect, IsWindowVisible,
            },
        },
    };
    let (p, s) = (m.position(), m.size());
    let screen = RECT {
        left: p.x,
        top: p.y,
        right: p.x + s.width as i32,
        bottom: p.y + s.height as i32,
    };
    let mut after = None;
    // The window that takes the clicks, one per monitor with a bar.
    while let Ok(bar) = unsafe { FindWindowExW(None, after, w!("SmoothShell"), w!("Smooth")) } {
        after = Some(bar);
        let mut r = RECT::default();
        let corner = |r: RECT| POINT {
            x: r.left,
            y: r.top,
        };
        if unsafe { GetWindowRect(bar, &mut r).is_err() || !PtInRect(&screen, corner(r)).as_bool() }
        {
            continue;
        }
        follow(bar);
        if !unsafe { IsWindowVisible(bar) }.as_bool() {
            return Some(None);
        }
        let Some(end) = row_end(bar, y) else {
            return Some(None);
        };
        let mut pointer = POINT::default();
        let color = unsafe {
            let _ = GetCursorPos(&mut pointer);
            (calm && !PtInRect(&r, pointer).as_bool()).then(|| {
                let dc = GetDC(None);
                // 3 units before the end there is nothing but background.
                let c = GetPixel(dc, end - (3.0 * unit) as i32, y).0;
                ReleaseDC(None, dc);
                c
            })
        };
        let color = color
            .filter(|c| *c != CLR_INVALID)
            .map(|c| [c as u8, (c >> 8) as u8, (c >> 16) as u8]);
        return Some(Some((end, color)));
    }
    after.map(|_| None)
}

#[cfg(not(windows))]
#[allow(clippy::type_complexity)]
fn smooth_row(
    _: &tauri::Monitor,
    _: i32,
    _: f64,
    _: bool,
) -> Option<Option<(i32, Option<[u8; 3]>)>> {
    None
}

/// Right end of the islands at the height `y`. Smooth cuts this window to them, so its region lists
/// them; what is open below the row does not count. None when there is just one: that is the pill
/// saying something while a fullscreen app has the screen.
#[cfg(windows)]
fn row_end(bar: windows::Win32::Foundation::HWND, y: i32) -> Option<i32> {
    use windows::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{
            CombineRgn, CreateRectRgn, DeleteObject, GetRgnBox, GetWindowRgn, COMPLEXREGION,
            RGN_AND,
        },
        UI::WindowsAndMessaging::GetWindowRect,
    };
    let (mut r, mut row) = (RECT::default(), RECT::default());
    unsafe {
        GetWindowRect(bar, &mut r).ok()?;
        let line = CreateRectRgn(0, y - r.top, r.right - r.left, y - r.top + 1);
        let islands = CreateRectRgn(0, 0, 0, 0);
        GetWindowRgn(bar, islands);
        let kind = CombineRgn(Some(islands), Some(islands), Some(line), RGN_AND);
        GetRgnBox(islands, &mut row);
        let _ = DeleteObject(islands.into());
        let _ = DeleteObject(line.into());
        (kind == COMPLEXREGION).then_some(r.left + row.right)
    }
}

/// Wakes `overlay_loop` whenever a window of the bar's program moves or changes its size, so the
/// island moves together with the others. Main thread only: Windows reports to its message loop.
#[cfg(windows)]
fn follow(bar: windows::Win32::Foundation::HWND) {
    use std::cell::Cell;
    use windows::Win32::{
        Foundation::HWND,
        UI::{
            Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
            WindowsAndMessaging::{
                GetWindowThreadProcessId, EVENT_OBJECT_LOCATIONCHANGE, OBJID_WINDOW,
                WINEVENT_OUTOFCONTEXT,
            },
        },
    };
    thread_local!(static HOOK: Cell<(u32, HWINEVENTHOOK)> = Cell::default());
    unsafe extern "system" fn moved(
        _: HWINEVENTHOOK,
        _: u32,
        _: HWND,
        object: i32,
        _: i32,
        _: u32,
        _: u32,
    ) {
        if object == OBJID_WINDOW.0 {
            wake();
        }
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(bar, Some(&mut pid)) };
    let (followed, hook) = HOOK.get();
    if pid == followed {
        return;
    }
    // Smooth was started (again).
    let event = EVENT_OBJECT_LOCATIONCHANGE;
    let flags = WINEVENT_OUTOFCONTEXT;
    let hook = unsafe {
        let _ = UnhookWinEvent(hook);
        SetWinEventHook(event, event, None, Some(moved), pid, 0, flags)
    };
    HOOK.set((pid, hook));
}

/// Can a window that fills a monitor be a fullscreen app? Click-through ones are overlays (`smooth
/// --try` has one beside the taskbar), and with one monitor the desktop fills it too.
#[cfg(windows)]
fn is_app(class: &str, ex_style: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::WS_EX_TRANSPARENT;
    ex_style & WS_EX_TRANSPARENT.0 == 0 && !matches!(class, "Progman" | "WorkerW")
}

/// True when a window filling exactly this monitor (a fullscreen video or game) is above its
/// taskbar, focused or not: a fullscreen video on the second monitor while you work on the main
/// one still covers that taskbar. Maximized windows stop at the taskbar, so they do not count.
#[cfg(windows)]
fn fullscreen_on(m: &tauri::Monitor) -> bool {
    use windows::{
        core::BOOL,
        Win32::{
            Foundation::{HWND, LPARAM, RECT},
            Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
            UI::WindowsAndMessaging::{
                EnumWindows, GetClassNameW, GetWindowLongPtrW, GetWindowRect,
                GetWindowThreadProcessId, IsWindowVisible, GWL_EXSTYLE,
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
        let mut class = [0u16; 32];
        let n = GetClassNameW(h, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        let (x0, y0, x1, y1) = s.mon;
        if (r.left, r.top, r.right, r.bottom) == s.mon
            && is_app(&class, GetWindowLongPtrW(h, GWL_EXSTYLE) as u32)
        {
            s.full = true;
            return false.into();
        }
        let on_mon = r.left >= x0 && r.right <= x1 && r.top >= y0 && r.bottom <= y1;
        // Reached this monitor's taskbar first: it is on top, nothing covers it.
        (!(class == "Shell_SecondaryTrayWnd" && on_mon)).into()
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

/// Shows the panel in the second taskbar, or the islands beside a custom bar, when the option is on
/// and that bar exists; hides the rest. Cheap when nothing changed. `calm`: see `island_spot`.
fn place_overlay(app: &AppHandle, calm: bool) {
    let icons = OVERLAY_JS.lock().unwrap().1;
    let custom = CUSTOM_BAR
        .lock()
        .unwrap()
        .filter(|_| OVERLAY_ON.load(Ordering::Relaxed));
    let spot = (custom == Some(false))
        .then(|| taskbar_spot(app, icons))
        .flatten();
    put(app, OVERLAY, "index.html", spot);
    for (label, on_main) in ISLANDS {
        let spot = (custom == Some(true))
            .then(|| island_spot(app, on_main, calm))
            .flatten();
        put(app, label, "island.html", spot.as_ref().map(|s| (s.0, s.1)));
        if let (Some((_, _, js)), Some(w)) = (spot, app.get_webview_window(label)) {
            let old = PLACED.lock().unwrap().insert(label.into(), js.clone());
            if old.as_ref() != Some(&js) {
                let _ = w.eval(&js);
            }
        }
    }
}

/// Shows the window `label` at this place, or hides it without one.
fn put(
    app: &AppHandle,
    label: &str,
    page: &str,
    spot: Option<(PhysicalPosition<i32>, PhysicalSize<i32>)>,
) {
    let Some((pos, size)) = spot else {
        if let Some(w) = app.get_webview_window(label) {
            let _ = w.hide();
        }
        return;
    };
    let Ok(w) = overlay_window(app, label, page) else {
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

/// Every second, and when a custom bar moves: follow monitor and taskbar changes and stay above the
/// taskbar. On the main thread, like every other `place_overlay` call, so the window is never
/// created twice.
fn overlay_loop(app: AppHandle) {
    let (tx, rx) = mpsc::channel();
    let _ = WAKE.set(tx);
    thread::spawn(move || {
        let (mut seen, mut due, mut calm) = (None, Instant::now(), false);
        loop {
            if Instant::now() >= due {
                due = Instant::now() + Duration::from_secs(1);
                // Explorer can show its hidden taskbar for a moment, e.g. when tray icons are
                // added: only two equal looks in a row count.
                let now = custom_bar();
                if seen.replace(now) == Some(now)
                    && CUSTOM_BAR.lock().unwrap().replace(now) != Some(now)
                {
                    // Has the next poll check that this bar knows the icons: see `add_again`.
                    REDRAW.store(true, Ordering::Relaxed);
                }
            }
            let a = app.clone();
            let _ = app.run_on_main_thread(move || place_overlay(&a, calm));
            calm = rx.recv_timeout(Duration::from_secs(1)).is_err();
            while rx.try_recv().is_ok() {}
        }
    });
}

/// One device for the overlay pages: tooltip, tray icon pixels, then what the island draws instead
/// of those: battery level, Segoe Fluent Icons glyph and ring colour.
type Shown = (String, Vec<u8>, Option<u8>, char, [u8; 3]);

fn shown(tip: String, battery: Option<u8>, kind: Option<Kind>) -> Shown {
    let glyph = match kind {
        Some(Kind::Keyboard) => '\u{E765}',
        Some(Kind::Mouse) => '\u{E962}',
        Some(Kind::Headset) => '\u{E7F6}',
        Some(Kind::Gamepad) => '\u{E7FC}',
        // Bluetooth
        None => '\u{E702}',
    };
    let color = icon::color(battery.unwrap_or(0));
    (tip, icon::render(battery, kind), battery, glyph, color)
}

/// Same icons and tooltips as the tray, in the tray's order (`order`, newest first).
fn overlay_icons(order: &[String], devices: &[(&String, &Device, u8)]) -> Vec<Shown> {
    let mut icons: Vec<Shown> = order
        .iter()
        .filter_map(|id| devices.iter().find(|(i, _, _)| *i == id))
        .map(|(_, d, b)| shown(label(d, *b), Some(*b), d.kind))
        .collect();
    if icons.is_empty() {
        icons.push(shown(NO_DEVICES.into(), None, None));
    }
    icons
}

fn update_overlay(app: &AppHandle, devices: &[(&String, &Device, u8)]) {
    let icons = overlay_icons(&ORDER.lock().unwrap(), devices);
    let js = format!("render({})", serde_json::to_string(&icons).unwrap());
    *OVERLAY_JS.lock().unwrap() = (js.clone(), icons.len());
    for w in app.webview_windows().values() {
        let _ = w.eval(&js);
    }
    place_overlay(app, false);
}

/// Alert texts for devices that just dropped below LOW: once per drop, re-armed 5% above LOW, so a
/// level going back and forth around LOW alerts once. A disconnected device's value may be stale: it
/// counts as none.
fn low_alerts(devices: &[(String, Device)], notified: &mut HashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for (id, d) in devices {
        match d.battery.filter(|_| d.connected) {
            Some(b) if b < LOW => {
                if notified.insert(id.clone()) {
                    out.push(format!("{} is at {b}%", d.name));
                }
            }
            Some(b) if b >= LOW + 5 => {
                notified.remove(id);
            }
            _ => {}
        }
    }
    out
}

/// True when another copy holds this lock file; else it stays locked until this process ends. Two
/// copies would show every icon and alert twice and overwrite each other's `trays.txt`.
fn taken(lock: &std::path::Path) -> bool {
    let file = std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock);
    // Better two copies than none when there can be no lock file.
    let Ok(file) = file else { return false };
    let taken = matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock));
    // Closing the file would unlock it.
    std::mem::forget(file);
    taken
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
            if config_file(&handle, "lock").is_some_and(|f| taken(&f)) {
                eprintln!("Bluebatt is already running.");
                std::process::exit(0);
            }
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
                    // when nothing changed. Beside a custom bar a change is drawn again at the next
                    // poll: see `update_tray_main` for what Smooth misses the first time.
                    let changed = last.as_ref() != Some(&devices);
                    let again = changed && *CUSTOM_BAR.lock().unwrap() == Some(true);
                    if REDRAW.swap(again, Ordering::Relaxed) || changed {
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

    #[test]
    fn failed_write_keeps_the_old_file() {
        use super::replace_file;
        let dir = std::env::temp_dir().join(format!("bluebatt-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("trays.txt");
        replace_file(&file, "main").unwrap();
        replace_file(&file, "main\ndev_A").unwrap();
        // A folder is in the way of the new content.
        std::fs::create_dir(file.with_extension("tmp")).unwrap();
        assert!(replace_file(&file, "").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "main\ndev_A");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn second_copy_finds_the_lock_taken() {
        use super::taken;
        let lock = std::env::temp_dir().join(format!("bluebatt-lock-{}", std::process::id()));
        assert!(!taken(&lock));
        assert!(taken(&lock));
        // No place for a lock file: start anyway.
        assert!(!taken(&lock.join("missing")));
        std::fs::remove_file(&lock).unwrap();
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
        assert_eq!(at(Some(19)), 0); // back and forth around the limit: still the same drop
        assert_eq!(at(Some(14)), 0);
        assert_eq!(at(Some(20)), 0); // recovered: re-arms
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
            .map(|i| i.0)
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

    #[test]
    fn island_window_follows_the_strip() {
        use super::island_window;
        use tauri::{PhysicalPosition as P, PhysicalSize as S};
        // Leo's setup: Smooth at the top of a 4K monitor at 150% and a 1080p one left of it.
        assert_eq!(
            island_window(P::new(0, 0), S::new(3840, 2160), (87, 2160)),
            Some((P::new(0, 0), S::new(3840, 150), 31.0))
        );
        let (left, hd) = (P::new(-1920, 0), S::new(1920, 1080));
        assert_eq!(
            island_window(left, hd, (58, 1080)),
            Some((left, S::new(1920, 100), 31.0))
        );
        // Bar at the bottom.
        assert_eq!(
            island_window(left, hd, (0, 1022)),
            Some((P::new(-1920, 980), S::new(1920, 100), 69.0))
        );
        // No strip: the bar hides itself.
        assert_eq!(island_window(left, hd, (0, 1080)), None);
    }

    #[cfg(windows)]
    #[test]
    fn desktop_and_overlays_are_no_fullscreen_apps() {
        use super::is_app;
        use windows::Win32::UI::WindowsAndMessaging::WS_EX_TRANSPARENT;
        assert!(is_app("Chrome_WidgetWin_1", 0));
        assert!(!is_app("Progman", 0));
        assert!(!is_app("WorkerW", 0));
        assert!(!is_app("SmoothShell", WS_EX_TRANSPARENT.0));
    }

    /// With a real window, cut to boxes the way Smooth does it.
    #[cfg(windows)]
    #[test]
    fn row_ends_at_the_last_island() {
        use super::row_end;
        use windows::{
            core::w,
            Win32::{
                Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, RGN_OR},
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, WS_EX_TOOLWINDOW, WS_POPUP,
                },
            },
        };
        let end = |boxes: &[(i32, i32, i32, i32)]| unsafe {
            let (class, ex) = (w!("STATIC"), WS_EX_TOOLWINDOW);
            let h = CreateWindowExW(
                ex, class, None, WS_POPUP, 100, 0, 500, 300, None, None, None, None,
            )
            .unwrap();
            let all = CreateRectRgn(0, 0, 0, 0);
            for (l, t, r, b) in boxes {
                let one = CreateRectRgn(*l, *t, *r, *b);
                CombineRgn(Some(all), Some(all), Some(one), RGN_OR);
                let _ = DeleteObject(one.into());
            }
            SetWindowRgn(h, Some(all), false);
            let end = row_end(h, 31);
            DestroyWindow(h).unwrap();
            end
        };
        let (a, b) = ((0, 0, 40, 51), (48, 0, 120, 51));
        assert_eq!(end(&[a, b]), Some(220));
        // A menu open below reaches further, but is not part of the row.
        assert_eq!(end(&[a, b, (60, 60, 400, 300)]), Some(220));
        // Only the pill, or nothing: a fullscreen app has the screen.
        assert_eq!(end(&[a]), None);
        assert_eq!(end(&[]), None);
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
