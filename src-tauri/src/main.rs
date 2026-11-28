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
    AppHandle, RunEvent,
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

/// Notifies once when a device drops below LOW; re-arms when it recovers.
fn notify_low(app: &AppHandle, devices: &[(String, Device)], notified: &mut HashSet<String>) {
    for (id, d) in devices {
        match d.battery {
            Some(b) if b < LOW => {
                if notified.insert(id.clone()) {
                    let _ = app
                        .notification()
                        .builder()
                        .title("Low battery")
                        .body(format!("{} is at {b}%", d.name))
                        .show();
                }
            }
            Some(_) => {
                notified.remove(id);
            }
            None => {}
        }
    }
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
            thread::spawn(move || {
                battery::init_thread();
                let mut notified = HashSet::new();
                let mut last = None;
                loop {
                    let devices = with_ids(battery::read_devices());
                    // Redrawing writes icon files on Linux and makes some panels flicker; skip it
                    // when nothing changed.
                    if last.as_ref() != Some(&devices) {
                        update_tray(&handle, &tx, devices.clone());
                        last = Some(devices.clone());
                    }
                    notify_low(&handle, &devices, &mut notified);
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
            if let RunEvent::Exit = event {
                eprintln!("bluebatt: exiting normally");
            }
            // No windows exist, so keep running unless Quit asked for an exit code.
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
