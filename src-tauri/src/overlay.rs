//! Tray option "Show on second / custom taskbar": the devices in the second monitor's taskbar, or as
//! an island in a custom bar (Smooth) that replaced the taskbar.

use crate::{
    battery::{Device, Kind},
    config_file, icon, label, replace_file, NO_DEVICES, ORDER, REDRAW,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{
    menu::Menu, webview::PageLoadEvent, AppHandle, LogicalSize, Manager, PhysicalPosition,
    PhysicalSize, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};

/// Windows shows tray icons only on the main taskbar. "Show on second / custom taskbar" draws the
/// devices as pills in a see-through always-on-top window pinned to the second monitor's taskbar.
const OVERLAY: &str = "overlay";
/// Smooth (https://github.com/fursonek/smooth) replaces the taskbar and tucks tray icons away. The
/// same option then adds each device as one more island at the end of its bar (src/island.html), on
/// the main (true) and the first other monitor.
const ISLANDS: [(&str, bool); 2] = [("island-main", true), ("island-second", false)];
/// Measures of Smooth 0.6 in its units (pixels at 100%): the strip its bar reserves, the middle of
/// the islands from the edge of the screen, and the gap between them.
const STRIP: f64 = 58.0;
const MIDDLE: f64 = 31.0;
const ISLAND_GAP: f64 = 8.0;
/// Height of an island window in those units: the strip and room for the shadow below it.
const ISLAND_WINDOW: f64 = 100.0;
/// Height of the second taskbar's panel and width of one device in it, at 100% scale (the shapes are
/// in src/index.html, which has the same proportions).
const SLOT: f64 = 32.0;
const PILL: f64 = 80.0;
/// Room left for the clock at the right end of a secondary taskbar, plus a 12 px gap before it.
/// shortcut: measured on Windows 11 at 100% with the default clock; a wider clock would overlap.
const CLOCK_WIDTH: f64 = 108.0;
/// Extra room when the clock shows seconds (":27" made it ~18 px wider at 100%).
const SECONDS_WIDTH: f64 = 24.0;

/// "Show seconds in system tray clock" (Settings > Personalization > Taskbar).
fn clock_shows_seconds() -> bool {
    setting_on(r"Explorer\Advanced", "ShowSecondsInSystemClock")
}

/// Light "Windows mode" (Settings > Personalization > Colors): the taskbar is light.
pub fn light_taskbar() -> bool {
    setting_on(r"Themes\Personalize", "SystemUsesLightTheme")
}

/// Is this Windows setting of the current user there and not 0?
#[cfg(windows)]
fn setting_on(key: &str, name: &str) -> bool {
    use windows::{
        core::HSTRING,
        Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
    };
    let key = format!(r"Software\Microsoft\Windows\CurrentVersion\{key}");
    let mut v = 0u32;
    let mut n = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as _),
            Some(&mut n),
        )
    };
    r.is_ok() && v != 0
}

#[cfg(not(windows))]
fn setting_on(_: &str, _: &str) -> bool {
    false
}

pub static OVERLAY_ON: AtomicBool = AtomicBool::new(false);
/// Latest `render(...)` call for the overlay and its icon count, replayed when the page loads.
static OVERLAY_JS: Mutex<(String, usize)> = Mutex::new((String::new(), 1));
/// Whether a custom bar replaced the taskbar. None: not known yet, so nothing is shown.
pub static CUSTOM_BAR: Mutex<Option<bool>> = Mutex::new(None);
/// Latest `place(...)` call of each island window; it runs again only when it changed.
static PLACED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
/// The tray menu, also opened by a right-click on an island.
pub static MENU: Mutex<Option<Menu<tauri::Wry>>> = Mutex::new(None);
/// The menu is open over an island: windows raised now would cover it.
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
/// Left, top, width and height of each island in its window, as its page last said.
static ISLAND_AT: Mutex<BTreeMap<String, [i32; 4]>> = Mutex::new(BTreeMap::new());
static WAKE: OnceLock<mpsc::Sender<()>> = OnceLock::new();

/// Makes `overlay_loop` look right away instead of at the next second.
fn wake() {
    if let Some(tx) = WAKE.get() {
        let _ = tx.send(());
    }
}

fn overlay_size(icons: usize) -> LogicalSize<f64> {
    LogicalSize::new(icons.max(1) as f64 * PILL, SLOT)
}

/// `overlay.txt` holds "1" when the option is on.
pub fn load_overlay_on(app: &AppHandle) -> bool {
    config_file(app, "overlay.txt")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|s| s.starts_with('1'))
}

pub fn set_overlay_on(app: &AppHandle, on: bool) {
    OVERLAY_ON.store(on, Ordering::Relaxed);
    if let Some(p) = config_file(app, "overlay.txt") {
        let _ = replace_file(&p, if on { "1" } else { "0" });
    }
    if !on {
        // Hidden pages would keep their memory (~280 MB); `overlay_window` makes them again.
        for w in app.webview_windows().values() {
            let _ = w.destroy();
        }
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
        // An island's page has a new size, so the last answer about its place no longer holds.
        .on_document_title_changed(|w, _| {
            PLACED.lock().unwrap().remove(w.label());
            wake();
        })
        .on_page_load(|w, p| {
            if p.event() == PageLoadEvent::Finished {
                let _ = w.eval(&OVERLAY_JS.lock().unwrap().0);
                PLACED.lock().unwrap().remove(w.label());
                ISLAND_AT.lock().unwrap().remove(w.label());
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

/// Runs `render(...)` or `place(...)` in a page and remembers where its island is now.
fn run(w: &tauri::WebviewWindow, js: &str) {
    let label = w.label().to_string();
    let _ = w.eval_with_callback(js, move |at| {
        // "null" for an island that is away, and for the page of the second taskbar.
        let at: Option<[i32; 4]> = serde_json::from_str(&at).unwrap_or(None);
        let mut all = ISLAND_AT.lock().unwrap();
        let old = match at {
            Some(at) => all.insert(label.clone(), at),
            None => all.remove(&label),
        };
        if old != at {
            // `place_overlay` moves the right-click window there.
            wake();
        }
    });
}

/// Is a menu of this app open, or the click that closed it still waiting to be handled? Main thread
/// only.
#[cfg(windows)]
pub fn menu_in_use() -> bool {
    use windows::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            GetGUIThreadInfo, PeekMessageW, GUITHREADINFO, GUI_INMENUMODE, MSG, PM_NOREMOVE,
            WM_COMMAND,
        },
    };
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let open = GetGUIThreadInfo(GetCurrentThreadId(), &mut info).is_ok()
            && info.flags.contains(GUI_INMENUMODE);
        // The chosen line arrives as a message of its own, after the menu has closed.
        open || PeekMessageW(
            &mut MSG::default(),
            None,
            WM_COMMAND,
            WM_COMMAND,
            PM_NOREMOVE,
        )
        .as_bool()
    }
}

#[cfg(not(windows))]
pub fn menu_in_use() -> bool {
    false
}

/// Opens the tray menu at the pointer. Returns when it is closed again; main thread only.
#[cfg(windows)]
fn open_menu(app: &AppHandle, label: &str) {
    // This copy stays alive when a new menu replaces it while it is open.
    let menu = MENU.lock().unwrap().clone();
    let (Some(menu), Some(w)) = (menu, app.get_webview_window(label)) else {
        return;
    };
    if !MENU_OPEN.swap(true, Ordering::Relaxed) {
        let _ = w.popup_menu(&menu);
        MENU_OPEN.store(false, Ordering::Relaxed);
    }
}

/// Keeps an all but invisible window over the island `label` that opens the menu on a right-click:
/// the island's own window spans the monitor, so it lets every click through. `at`: left, top,
/// width and height on the screen, None hides it. Main thread only.
#[cfg(windows)]
fn click_window(app: &AppHandle, label: &'static str, at: Option<[i32; 4]>) {
    use std::cell::RefCell;
    use windows::{
        core::w,
        Win32::{
            Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM},
            UI::WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, LoadCursorW, RegisterClassW,
                SetLayeredWindowAttributes, SetWindowPos, ShowWindow, HWND_TOPMOST, IDC_ARROW,
                LWA_ALPHA, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WM_RBUTTONUP, WNDCLASSW,
                WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    };
    thread_local!(static ALL: RefCell<Vec<(HWND, &'static str, AppHandle)>> = RefCell::default());
    unsafe extern "system" fn on_message(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_RBUTTONUP {
            // The list is free again before the menu opens, which can take as long as it likes.
            let found = ALL.with_borrow(|all| {
                all.iter()
                    .find(|(i, ..)| *i == h)
                    .map(|(_, label, app)| (*label, app.clone()))
            });
            if let Some((label, app)) = found {
                open_menu(&app, label);
            }
            return LRESULT(0);
        }
        DefWindowProcW(h, msg, w, l)
    }
    let known = ALL.with_borrow(|all| all.iter().find(|(_, l, _)| *l == label).map(|(h, ..)| *h));
    let Some([x, y, width, height]) = at else {
        if let Some(h) = known {
            let _ = unsafe { ShowWindow(h, SW_HIDE) };
        }
        return;
    };
    let h = match known {
        Some(h) => h,
        None => {
            let class = w!("BluebattIsland");
            let made = unsafe {
                // Fails for the second island: the class is there already.
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(on_message),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    lpszClassName: class,
                    ..Default::default()
                });
                let ex = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
                CreateWindowExW(
                    ex, class, None, WS_POPUP, 0, 0, 0, 0, None, None, None, None,
                )
            };
            let Ok(h) = made else { return };
            // Fully see-through windows get no clicks; 1 of 255 cannot be seen.
            let _ = unsafe { SetLayeredWindowAttributes(h, COLORREF(0), 1, LWA_ALPHA) };
            ALL.with_borrow_mut(|all| all.push((h, label, app.clone())));
            h
        }
    };
    let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
    let _ = unsafe { SetWindowPos(h, Some(HWND_TOPMOST), x, y, width, height, flags) };
}

#[cfg(not(windows))]
fn click_window(_: &AppHandle, _: &'static str, _: Option<[i32; 4]>) {}

/// Is this window hidden, or there but fully see-through?
#[cfg(windows)]
fn unseen(h: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetLayeredWindowAttributes, IsWindowVisible, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
    };
    let (mut alpha, mut flags) = (255, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
    // Fails for windows without such an opacity: those can be seen.
    let layered =
        unsafe { GetLayeredWindowAttributes(h, None, Some(&mut alpha), Some(&mut flags)) }.is_ok();
    !unsafe { IsWindowVisible(h) }.as_bool() || (layered && flags.contains(LWA_ALPHA) && alpha == 0)
}

/// True when a custom bar replaced the taskbar: Explorer's own one still exists but is hidden
/// (Smooth 0.6) or has opacity 0 (Smooth 0.7). Mods that only restyle Explorer's taskbar keep it
/// visible and work like the normal one.
#[cfg(windows)]
fn custom_bar() -> bool {
    use windows::{
        core::w,
        Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{FindWindowExW, GetShellWindow, GetWindowThreadProcessId},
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
            return unseen(h);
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
pub fn place_overlay(app: &AppHandle, calm: bool) {
    if MENU_OPEN.load(Ordering::Relaxed) {
        return;
    }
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
        let at = ISLAND_AT.lock().unwrap().get(label).copied();
        let at = spot
            .as_ref()
            .zip(at)
            .map(|((pos, ..), [x, y, w, h])| [pos.x + x, pos.y + y, w, h]);
        click_window(app, label, at);
        if let (Some((_, _, js)), Some(w)) = (spot, app.get_webview_window(label)) {
            let old = PLACED.lock().unwrap().insert(label.into(), js.clone());
            if old.as_ref() != Some(&js) {
                run(&w, &js);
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
pub fn overlay_loop(app: AppHandle) {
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

/// One device for the overlay pages: tooltip, battery level, Segoe Fluent Icons glyph and the colour
/// of its fill.
type Shown = (String, Option<u8>, char, [u8; 3]);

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
    (tip, battery, glyph, color)
}

/// Same devices and tooltips as the tray, in the tray's order (`order`, newest first).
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

pub fn update_overlay(app: &AppHandle, devices: &[(&String, &Device, u8)]) {
    let icons = overlay_icons(&ORDER.lock().unwrap(), devices);
    let js = format!(
        "render({}, {})",
        serde_json::to_string(&icons).unwrap(),
        light_taskbar()
    );
    *OVERLAY_JS.lock().unwrap() = (js.clone(), icons.len());
    for w in app.webview_windows().values() {
        run(w, &js);
    }
    place_overlay(app, false);
}

#[cfg(test)]
mod tests {
    use super::Device;

    #[test]
    fn overlay_follows_tray_order() {
        use super::{overlay_icons, NO_DEVICES};
        let d = |name: &str| Device {
            name: name.into(),
            battery: Some(50),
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
        // Nothing to show: one pill without a level.
        assert_eq!(overlay_icons(&order, &[])[0].0, NO_DEVICES);
    }

    #[test]
    fn second_taskbar_spot() {
        use super::spot_in_taskbar;
        use tauri::{PhysicalPosition as P, PhysicalSize as S};
        // Leo's setup: second monitor left of the main one, 1080p, 48 px taskbar at the bottom.
        let left = P::new(-1920, 0);
        let hd = S::new(1920, 1080);
        // 2 pills = 160x32, right edge 96 px (clock) from the monitor edge, centred in the bar.
        assert_eq!(
            spot_in_taskbar(left, hd, 1032, 1.0, 96.0, 2),
            Some((P::new(-256, 1040), S::new(160, 32)))
        );
        // No devices still shows one (empty) pill.
        assert_eq!(
            spot_in_taskbar(left, hd, 1032, 1.0, 96.0, 0),
            Some((P::new(-176, 1040), S::new(80, 32)))
        );
        // 150% scale: everything 1.5x (72 px taskbar).
        assert_eq!(
            spot_in_taskbar(P::new(1920, 0), hd, 1008, 1.5, 96.0, 1),
            Some((P::new(1920 + 1920 - 144 - 120, 1020), S::new(120, 48)))
        );
        // Clock with seconds: 24 px more room.
        assert_eq!(
            spot_in_taskbar(left, hd, 1032, 1.0, 120.0, 1),
            Some((P::new(-200, 1040), S::new(80, 32)))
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

    /// With a real window, made see-through the way Smooth 0.7 does it to the taskbar.
    #[cfg(windows)]
    #[test]
    fn see_through_taskbar_counts_as_replaced() {
        use super::unseen;
        use windows::{
            core::w,
            Win32::{
                Foundation::COLORREF,
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, SetLayeredWindowAttributes, ShowWindow,
                    LWA_ALPHA, SW_HIDE, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
                },
            },
        };
        for ex in [WS_EX_TOOLWINDOW, WS_EX_TOOLWINDOW | WS_EX_LAYERED] {
            unsafe {
                let (class, style) = (w!("STATIC"), WS_POPUP | WS_VISIBLE);
                let h = CreateWindowExW(ex, class, None, style, 0, 0, 9, 9, None, None, None, None)
                    .unwrap();
                assert!(!unseen(h));
                if ex.contains(WS_EX_LAYERED) {
                    for (alpha, want) in [(0, true), (1, false), (255, false)] {
                        SetLayeredWindowAttributes(h, COLORREF(0), alpha, LWA_ALPHA).unwrap();
                        assert_eq!(unseen(h), want);
                    }
                }
                let _ = ShowWindow(h, SW_HIDE);
                assert!(unseen(h));
                DestroyWindow(h).unwrap();
            }
        }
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
