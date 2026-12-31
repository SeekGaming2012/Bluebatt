#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod battery;
mod icon;
mod overlay;

use battery::{Device, Kind};
use icon::LOW;
use overlay::{
    light_taskbar, load_overlay_on, menu_in_use, overlay_loop, place_overlay, set_overlay_on,
    update_overlay, CUSTOM_BAR, MENU, OVERLAY_ON,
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
    tray::{TrayIcon, TrayIconBuilder},
    AppHandle, Manager, RunEvent,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_notification::NotificationExt;

// A read takes ~30 ms on Windows (one D-Bus call on Linux), and the tray is redrawn only on
// changes, so poll often enough that an icon goes and comes back within 10 s of its device.
const POLL: Duration = Duration::from_secs(10);
/// Wait after a device connected or disconnected (or "Refresh now"), for `SOON_POLLS` polls: the
/// level can come a moment after the connection. Over the 2 s in which Smooth can miss a redraw.
const SOON: Duration = Duration::from_secs(3);
const SOON_POLLS: u8 = 2;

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
        icon::render(pct, kind, light_taskbar()),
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
    // For a right-click on an island.
    *MENU.lock().unwrap() = Some(menu.clone());
    // Made by `create_in_slot` with the first battery icon.
    if let Some(t) = app.tray_by_id(APP) {
        // A new menu frees the old one, and a click in that one would then do nothing: while it is
        // open it stays, and the next poll draws again.
        if menu_in_use() {
            REDRAW.store(true, Ordering::Relaxed);
        } else {
            done = done.and(t.set_menu(Some(menu.clone())));
        }
        // Nothing new, but it finds out whether the tray knows the icon with the menu.
        done = done.and(on_icon(&t, || t.set_tooltip(Some("Bluebatt"))));
    }
    update_overlay(app, &devices);
    done
}

/// Tray ids, newest created first: the order Windows shows them in, copied on the second taskbar.
static ORDER: Mutex<Vec<String>> = Mutex::new(Vec::new());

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

/// Alert texts for devices that just dropped below LOW: once per drop, re-armed 5% above LOW, so a
/// level going back and forth around LOW alerts once. No value (disconnected) changes nothing.
fn low_alerts(devices: &[(String, Device)], notified: &mut HashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for (id, d) in devices {
        match d.battery {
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
    let watch_tx = tx.clone();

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
            // Before the first menu, which shows it.
            OVERLAY_ON.store(load_overlay_on(&handle), Ordering::Relaxed);
            // Give Quit/Refresh a menu before the first (possibly slow) poll finishes.
            update_tray(&handle, vec![]);
            overlay_loop(handle.clone());
            thread::spawn(move || {
                battery::init_thread();
                // Wakes this loop when a device connects or disconnects.
                let _watchers = battery::watch(&watch_tx);
                let mut soon = 0;
                let mut woken = false;
                let mut notified = HashSet::new();
                let mut last = None;
                loop {
                    let devices = with_ids(battery::read_devices());
                    // Redrawing writes icon files on Linux and makes some panels flicker; skip it
                    // when nothing changed. Beside a custom bar a change is drawn again at the next
                    // poll: see `update_tray_main` for what Smooth misses the first time.
                    let look = (light_taskbar(), devices.clone());
                    let changed = last.as_ref() != Some(&look);
                    let again = (changed || woken) && *CUSTOM_BAR.lock().unwrap() == Some(true);
                    if REDRAW.swap(again, Ordering::Relaxed) || changed {
                        update_tray(&handle, devices.clone());
                        last = Some(look);
                    }
                    for body in low_alerts(&devices, &mut notified) {
                        let _ = handle
                            .notification()
                            .builder()
                            .title("Low battery")
                            .body(body)
                            .show();
                    }
                    // Wakes early on "Refresh now" and when a device connects or disconnects.
                    woken = rx.recv_timeout(if soon > 0 { SOON } else { POLL }).is_ok();
                    soon = if woken {
                        SOON_POLLS
                    } else {
                        soon.saturating_sub(1)
                    };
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
        let mut at = |battery| {
            let d = Device {
                name: "Pad".into(),
                battery,
                kind: None,
            };
            low_alerts(&[("dev_Pad".into(), d)], &mut notified).len()
        };
        assert_eq!(at(Some(14)), 1);
        assert_eq!(at(Some(14)), 0); // already told
        assert_eq!(at(None), 0); // no value for a while: changes nothing
        assert_eq!(at(Some(10)), 0);
        assert_eq!(at(Some(19)), 0); // back and forth around the limit: still the same drop
        assert_eq!(at(Some(14)), 0);
        assert_eq!(at(Some(20)), 0); // recovered: re-arms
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
