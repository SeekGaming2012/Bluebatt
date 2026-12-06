#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod battery;
mod icon;
mod overlay;

use battery::{Device, Kind};
use icon::LOW;
use overlay::{
    load_overlay_on, overlay_loop, place_overlay, set_overlay_on, update_overlay, OVERLAY_ON,
};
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
    AppHandle, Manager, RunEvent,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_notification::NotificationExt;

// A read takes ~30 ms on Windows (one D-Bus call on Linux), and the tray is redrawn only on
// changes, so poll often enough that a disconnected device disappears within 10 s.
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
        None => {
            // Built with its picture: before the taskbar exists (at login) updates fail, and
            // tray-icon re-adds the icon from what it was built with once the taskbar appears.
            TrayIconBuilder::with_id(id)
                .icon(img)
                .tooltip(tip)
                .build(app)?;
            // Windows puts a new tray icon left of the others; a hidden one keeps its slot.
            // Only after a successful build, or a retry would list the id twice.
            ORDER.lock().unwrap().insert(0, id.to_string());
            save_order(app, id);
            return Ok(());
        }
    };
    // It may have been hidden when the device went away.
    tray.set_visible(true)?;
    tray.set_icon(Some(img))?;
    tray.set_tooltip(Some(tip))?;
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
        .filter_map(|(id, d)| Some((id, d, d.battery.filter(|_| d.connected)?)))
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
    // The app's own icon with the menu, made after the first battery icon so that one keeps the
    // icon number Windows already shows on the taskbar; Windows puts this new one behind the ^.
    let app_tray = match app.tray_by_id(APP) {
        Some(t) => t,
        None => {
            let mut b = TrayIconBuilder::with_id(APP).tooltip("Bluebatt");
            if let Some(i) = app.default_window_icon() {
                b = b.icon(i.clone());
            }
            b.build(app)?
        }
    };
    app_tray.set_menu(Some(menu.clone()))?;
    // Hide icons that were shown last time but not now. Hidden, not removed: Windows remembers
    // "always show" per icon number, and a re-created icon would get a new number and be hidden
    // behind the ^ arrow again when the device comes back.
    let before = std::mem::replace(&mut *SHOWN.lock().unwrap(), keep.clone());
    for id in before.iter().filter(|id| !keep.contains(id)) {
        hide(app, id);
    }
    update_overlay(app, &devices);
    Ok(())
}

/// Before the taskbar exists (at login) hiding fails: keep the icon in SHOWN and redraw on the
/// next poll, so it is hidden once the taskbar is there instead of staying as a blank icon.
fn hide(app: &AppHandle, id: &str) {
    if let Some(t) = app.tray_by_id(id) {
        if t.set_visible(false).is_err() {
            SHOWN.lock().unwrap().push(id.to_string());
            REDRAW.store(true, Ordering::Relaxed);
        }
    }
}

static SHOWN: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Tray ids, newest created first: the order Windows shows them in, copied on the second taskbar.
static ORDER: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Windows keys a tray icon's "always show" setting by icon number, and tray-icon numbers icons
/// in creation order. This file keeps device ids in the order their icons were first created, so
/// the next start re-creates them (hidden) in that order and each device gets its number back.
/// shortcut: never pruned, an unpaired device keeps a hidden icon; delete the file to reset.
fn order_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("tray_order.txt"))
}

/// The file's text with `id` added at the end; None if it is already there or is the empty icon.
/// Append-only, so a restore that fails halfway never drops the ids after it.
fn with_order_id(saved: &str, id: &str) -> Option<String> {
    (id != MAIN && !saved.lines().any(|l| l == id)).then(|| format!("{saved}{id}\n"))
}

fn save_order(app: &AppHandle, id: &str) {
    let Some(p) = order_file(app) else { return };
    let saved = std::fs::read_to_string(&p).unwrap_or_default();
    if let Some(text) = with_order_id(&saved, id) {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, text);
    }
}

/// Runs after the first `update_tray`, so the empty and app icons keep numbers 1 and 2 as before.
fn restore_order(app: &AppHandle) {
    let Some(saved) = order_file(app).and_then(|p| std::fs::read_to_string(p).ok()) else {
        return;
    };
    for id in saved.lines().filter(|id| !id.is_empty()) {
        if app.tray_by_id(id).is_none() && show(app, id, None, None, "").is_ok() {
            hide(app, id);
        }
    }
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
            let h = handle.clone();
            let _ = handle.run_on_main_thread(move || restore_order(&h));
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
    fn tooltip_fits_windows_limit() {
        use super::tray_tip;
        assert_eq!(tray_tip("Pad: 50%"), "Pad: 50%");
        assert_eq!(tray_tip(&"a".repeat(200)).len(), 127);
        // 63 emoji = 126 units; a 64th would make 128.
        assert_eq!(tray_tip(&"🎮".repeat(70)).chars().count(), 63);
    }

    #[test]
    fn order_file_appends_new_device_ids_once() {
        use super::{with_order_id, MAIN};
        assert_eq!(with_order_id("", "dev_Pad").as_deref(), Some("dev_Pad\n"));
        assert_eq!(
            with_order_id("dev_Pad\n", "dev_Keys").as_deref(),
            Some("dev_Pad\ndev_Keys\n")
        );
        assert_eq!(with_order_id("dev_Pad\ndev_Keys\n", "dev_Pad"), None); // restored, not re-added
        assert_eq!(with_order_id("dev_Pad\n", MAIN), None); // the empty icon is always first anyway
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
