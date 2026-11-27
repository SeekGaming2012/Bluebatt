#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod battery;
mod icon;

use battery::Device;
use std::{collections::HashSet, sync::mpsc, thread, time::Duration};
use tauri::{
    image::Image,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{TrayIcon, TrayIconBuilder},
    AppHandle, RunEvent,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_notification::NotificationExt;

const POLL: Duration = Duration::from_secs(60);
const LOW: u8 = 20;

fn label(d: &Device) -> String {
    let level = d.battery.map_or("n/a".to_string(), |b| format!("{b}%"));
    let state = if d.connected { "" } else { " (disconnected)" };
    format!("{}: {level}{state}", d.name)
}

fn update_tray(app: &AppHandle, tray: &TrayIcon, devices: &[Device]) -> tauri::Result<()> {
    let lowest = devices.iter().filter_map(|d| d.battery).min();
    // Devices without a battery value (disconnected, "n/a") are not worth a line.
    let devices: Vec<&Device> = devices.iter().filter(|d| d.battery.is_some()).collect();
    tray.set_icon(Some(Image::new_owned(
        icon::render(lowest),
        icon::SIZE as u32,
        icon::SIZE as u32,
    )))?;

    let tooltip = if devices.is_empty() {
        "Bluebatt: no devices with battery info".to_string()
    } else {
        {
            // Windows cuts tray tooltips at 127 UTF-16 units.
            let t = devices
                .iter()
                .map(|d| label(d))
                .collect::<Vec<_>>()
                .join("\n");
            t.chars().take(120).collect()
        }
    };
    tray.set_tooltip(Some(tooltip))?;

    let menu = Menu::new(app)?;
    for d in &devices {
        menu.append(&MenuItem::new(app, label(d), false, None::<&str>)?)?;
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
    tray.set_menu(Some(menu))
}

/// Notifies once when a device drops to LOW or below; re-arms when it recovers.
fn notify_low(app: &AppHandle, devices: &[Device], notified: &mut HashSet<String>) {
    for d in devices {
        match d.battery {
            Some(b) if b <= LOW => {
                if notified.insert(d.name.clone()) {
                    let _ = app
                        .notification()
                        .builder()
                        .title("Low battery")
                        .body(format!("{} is at {b}%", d.name))
                        .show();
                }
            }
            Some(_) => {
                notified.remove(&d.name);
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
            let tray = TrayIconBuilder::with_id("main")
                .icon(Image::new_owned(
                    icon::render(None),
                    icon::SIZE as u32,
                    icon::SIZE as u32,
                ))
                .tooltip("Bluebatt")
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
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;

            let handle = app.handle().clone();
            // Give Quit/Refresh a menu before the first (possibly slow) poll finishes.
            update_tray(&handle, &tray, &[])?;
            thread::spawn(move || {
                battery::init_thread();
                let mut notified = HashSet::new();
                loop {
                    let devices = battery::read_devices();
                    let _ = update_tray(&handle, &tray, &devices);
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
            // No windows exist, so keep running unless Quit asked for an exit code.
            if let RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        });
}
