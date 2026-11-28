#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod battery;
mod icon;

use battery::{Device, Kind};
use icon::LOW;
use std::{
    collections::HashSet,
    sync::{mpsc, Mutex},
    thread,
    time::Duration,
};
use tauri::{
    image::Image,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{TrayIcon, TrayIconBuilder},
    webview::PageLoadEvent,
    AppHandle, LogicalSize, Manager, PhysicalPosition, RunEvent, WebviewUrl, WebviewWindowBuilder,
    WindowEvent,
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

fn build_tray(app: &AppHandle, id: &str, tx: &mpsc::Sender<()>) -> tauri::Result<TrayIcon> {
    let tx = tx.clone();
    TrayIconBuilder::with_id(id)
        .on_menu_event(move |app, event| match event.id.as_ref() {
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
            }
            "overlay" => {
                let shown = app
                    .get_webview_window(OVERLAY)
                    .is_some_and(|w| w.is_visible().unwrap_or(false));
                if shown {
                    hide_overlay(app);
                } else {
                    let _ = open_overlay(app);
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)
}

fn show(
    app: &AppHandle,
    tx: &mpsc::Sender<()>,
    id: &str,
    pct: Option<u8>,
    kind: Option<Kind>,
    tip: &str,
    menu: &Menu<tauri::Wry>,
) -> tauri::Result<()> {
    let tray = match app.tray_by_id(id) {
        Some(t) => t,
        None => build_tray(app, id, tx)?,
    };
    // It may have been hidden when the device went away.
    tray.set_visible(true)?;
    tray.set_icon(Some(Image::new_owned(
        icon::render(pct, kind),
        icon::SIZE as u32,
        icon::SIZE as u32,
    )))?;
    // Windows cuts tray tooltips at 127 UTF-16 units.
    tray.set_tooltip(Some(tip.chars().take(120).collect::<String>()))?;
    tray.set_menu(Some(menu.clone()))
}

/// One tray icon per device with a battery value; an empty battery icon when there is none.
fn update_tray(app: &AppHandle, tx: &mpsc::Sender<()>, devices: Vec<(String, Device)>) {
    let (app2, tx) = (app.clone(), tx.clone());
    // Tray and menu objects must be created on the main thread.
    let _ = app.run_on_main_thread(move || {
        let _ = update_tray_main(&app2, &tx, &devices);
    });
}

fn update_tray_main(
    app: &AppHandle,
    tx: &mpsc::Sender<()>,
    devices: &[(String, Device)],
) -> tauri::Result<()> {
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
        menu.append(&MenuItem::new(
            app,
            "No devices with battery info",
            false,
            None::<&str>,
        )?)?;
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
    let overlay_on = app
        .get_webview_window(OVERLAY)
        .is_some_and(|w| w.is_visible().unwrap_or(false));
    menu.append(&CheckMenuItem::with_id(
        app,
        "overlay",
        "Show on screen",
        true,
        overlay_on,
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
        show(
            app,
            tx,
            MAIN,
            None,
            None,
            "Bluebatt: no devices with battery info",
            &menu,
        )?;
        keep.push(MAIN.to_string());
    }
    for (id, d, b) in &devices {
        show(app, tx, id, Some(*b), d.kind, &label(d, *b), &menu)?;
        keep.push(id.to_string());
    }
    // Hide icons that were shown last time but not now. Hidden, not removed: Windows remembers
    // "always show" per icon number, and a re-created icon would get a new number and be hidden
    // behind the ^ arrow again when the device comes back.
    for id in SHOWN
        .lock()
        .unwrap()
        .replace(keep.clone())
        .unwrap_or_default()
    {
        if !keep.contains(&id) {
            if let Some(t) = app.tray_by_id(&id) {
                let _ = t.set_visible(false);
            }
        }
    }
    Ok(())
}

static SHOWN: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// Small always-on-top window that can be dragged to any monitor (Windows only shows tray
/// icons on the main taskbar).
const OVERLAY: &str = "overlay";
const OVERLAY_WIDTH: f64 = 220.0;
const ROW: f64 = 22.0;

/// Latest `render(...)` call for the overlay and its row count, replayed when the page loads.
static OVERLAY_JS: Mutex<(String, usize)> = Mutex::new((String::new(), 1));

fn overlay_height(rows: usize) -> f64 {
    rows.max(1) as f64 * ROW + 12.0
}

/// Saved as "<shown 0|1> <x> <y>" (physical pixels) in the app config dir.
#[derive(Debug, PartialEq)]
struct OverlayState {
    shown: bool,
    pos: Option<(i32, i32)>,
}

fn parse_state(s: &str) -> OverlayState {
    let mut it = s.split_whitespace();
    let shown = it.next() == Some("1");
    let mut num = || it.next().and_then(|v| v.parse().ok());
    let pos = num().zip(num());
    OverlayState { shown, pos }
}

fn state_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("overlay.txt"))
}

fn load_state(app: &AppHandle) -> OverlayState {
    let s = state_file(app).and_then(|p| std::fs::read_to_string(p).ok());
    parse_state(s.as_deref().unwrap_or(""))
}

/// Read from disk once; dragging fires many `Moved` events, so only write after that.
static STATE: Mutex<Option<OverlayState>> = Mutex::new(None);

fn save_state(app: &AppHandle, change: impl FnOnce(&mut OverlayState)) {
    let mut guard = STATE.lock().unwrap();
    let st = guard.get_or_insert_with(|| load_state(app));
    change(st);
    let (x, y) = st.pos.map_or((String::new(), String::new()), |(x, y)| {
        (x.to_string(), y.to_string())
    });
    if let Some(p) = state_file(app) {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, format!("{} {x} {y}", st.shown as u8));
    }
}

fn open_overlay(app: &AppHandle) -> tauri::Result<()> {
    save_state(app, |s| s.shown = true);
    if let Some(w) = app.get_webview_window(OVERLAY) {
        return w.show();
    }
    let rows = OVERLAY_JS.lock().unwrap().1;
    let w = WebviewWindowBuilder::new(app, OVERLAY, WebviewUrl::default())
        .title("Bluebatt")
        .inner_size(OVERLAY_WIDTH, overlay_height(rows))
        .decorations(false)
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
    // Only restore the saved spot if it is still on a connected monitor.
    let saved = STATE.lock().unwrap().as_ref().and_then(|s| s.pos);
    if let Some((x, y)) = saved {
        let on_screen = w.available_monitors()?.iter().any(|m| {
            let (p, s) = (m.position(), m.size());
            x >= p.x && y >= p.y && x < p.x + s.width as i32 && y < p.y + s.height as i32
        });
        if on_screen {
            w.set_position(PhysicalPosition::new(x, y))?;
        }
    }
    let app2 = app.clone();
    w.on_window_event(move |e| match e {
        WindowEvent::Moved(p) => save_state(&app2, |s| s.pos = Some((p.x, p.y))),
        // Ignore Alt+F4: only the tray checkbox shows or hides it, so the tick stays right.
        WindowEvent::CloseRequested { api, .. } => api.prevent_close(),
        _ => {}
    });
    w.show()
}

fn hide_overlay(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(OVERLAY) {
        let _ = w.hide();
    }
    save_state(app, |s| s.shown = false);
}

fn update_overlay(app: &AppHandle, devices: &[(String, Device)]) {
    let rows: Vec<(&str, u8)> = devices
        .iter()
        .filter_map(|(_, d)| Some((d.name.as_str(), d.battery?)))
        .collect();
    let js = format!("render({}, {LOW})", serde_json::to_string(&rows).unwrap());
    *OVERLAY_JS.lock().unwrap() = (js.clone(), rows.len());
    if let Some(w) = app.get_webview_window(OVERLAY) {
        let _ = w.eval(&js);
        let _ = w.set_size(LogicalSize::new(OVERLAY_WIDTH, overlay_height(rows.len())));
    }
}

/// Alert texts for devices that just dropped below LOW: once per drop, re-armed when the
/// device is back at LOW or above.
fn low_alerts(devices: &[(String, Device)], notified: &mut HashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for (id, d) in devices {
        match d.battery {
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
        .setup(move |app| {
            let tx = tx.clone();
            let handle = app.handle().clone();
            // Give Quit/Refresh a menu before the first (possibly slow) poll finishes.
            update_tray(&handle, &tx, vec![]);
            if load_state(&handle).shown {
                let _ = open_overlay(&handle);
            }
            thread::spawn(move || {
                battery::init_thread();
                let mut notified = HashSet::new();
                let mut last = None;
                loop {
                    let devices = with_ids(battery::read_devices());
                    // Redrawing writes icon files on Linux and makes some panels flicker; skip it
                    // when nothing changed.
                    if last.as_ref() != Some(&devices) {
                        update_overlay(&handle, &devices);
                        update_tray(&handle, &tx, devices.clone());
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
    fn parses_overlay_state() {
        use super::{parse_state, OverlayState};
        let st = |shown, pos| OverlayState { shown, pos };
        assert_eq!(parse_state("1 -1920 40"), st(true, Some((-1920, 40))));
        assert_eq!(parse_state("0  "), st(false, None));
        assert_eq!(parse_state(""), st(false, None));
        assert_eq!(parse_state("1 12"), st(true, None));
    }

    #[test]
    fn low_alert_once_per_drop() {
        use super::low_alerts;
        let mut notified = Default::default();
        let mut at = |battery| {
            let d = Device {
                name: "Pad".into(),
                battery,
                connected: true,
                kind: None,
            };
            low_alerts(&[("dev_Pad".into(), d)], &mut notified).len()
        };
        assert_eq!(at(Some(14)), 1);
        assert_eq!(at(Some(14)), 0); // already told
        assert_eq!(at(None), 0); // no value for a while: changes nothing
        assert_eq!(at(Some(10)), 0);
        assert_eq!(at(Some(15)), 0); // recovered: re-arms
        assert_eq!(at(Some(14)), 1);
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
