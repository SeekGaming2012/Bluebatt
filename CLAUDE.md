# Bluebatt

Windows system-tray app (Rust + Tauri v2) that shows the battery level of paired Bluetooth devices.

## Workflow constraints
- Code is written on Linux, but the app only runs on Windows. Bluetooth APIs cannot be tested on Linux.
- Windows builds happen in GitHub Actions (`.github/workflows/build.yml`, runner `windows-latest`), producing an NSIS installer as an artifact. Do not try to build the installer locally.
- Validate Windows-only code on Linux with `cargo check --target x86_64-pc-windows-msvc` (run from `src-tauri/`; needs `rustup target add x86_64-pc-windows-msvc`). This type-checks but does not run anything.
- Windows-only code lives behind `#[cfg(windows)]`. A stub returns fake demo devices so the rest of the app can be exercised off Windows.

## Architecture
- Tray-only: no windows (`"windows": []` in `src-tauri/tauri.conf.json`). The app must keep running with zero windows.
- `src-tauri/src/main.rs`: tray icon, menu, polling thread (every 10 s, plus a "Refresh now" menu item; the tray is redrawn only when a device changed, a draw failed, e.g. no taskbar yet at login, or "Start with system" was clicked), low-battery notifications (< 15%, same as the red icon). Besides the battery icons, an "app" tray icon with the logo (`icons/logo.svg`, files made with `npx tauri icon`) carries the menu (battery icons have none); it is created right after the first slot's battery icon (see `trays.txt` under Known limits), and it lands behind the ^.
- Building on Windows from `M:\Leo's projects`: tauri-winres escapes the `'` in the icon path and RC fails. Build from a copy in a path without `'` (with `CARGO_TARGET_DIR` pointing back here).
- `src-tauri/src/battery.rs`: reads devices into `Device { name, battery: Option<u8>, connected, kind: Option<Kind> }`.
- `src-tauri/src/icon.rs`: draws the 32x32 RGBA tray icon, a copy of the Windows 11 battery icon (outline + fill: green > 60%, yellow 15-60%, red < 15%) under a top row with the keyboard/mouse/headset/gamepad pictogram (left, when known) and the % number (right).
- Overlay: Windows shows tray icons only on the main taskbar, so tray checkbox "Show on second taskbar" (saved as `1`/`0` in `overlay.txt` in the app config dir) pins a see-through always-on-top window (`src/index.html`, created in `main.rs`) in the first non-main monitor's taskbar, left of its clock (`CLOCK_WIDTH` = the 96 px clock measured at 100% scale + a 12 px gap Leo asked for). It copies the tray: 16 px icons in 32 px slots, newest created icon on the left (`ORDER`; hidden tray icons keep their slot because tray-icon hides with `NIS_HIDDEN`), same tooltips. A thread re-places and re-raises it every second, on the main thread so the window is never created twice (monitor changes; clicking a taskbar covers it) and hides it when there is no second bottom taskbar or a window filling that monitor is above its taskbar in Z-order (fullscreen, focused or not; checked with Edge; the unfocused case seen with Discord). Position math is `spot_in_taskbar` (tested). Checked on Leo's two 1080p monitors at 100% scale, so far only with the empty icon.
- Tray menu clicks: one app-wide `Builder::on_menu_event`. A tray's own `on_menu_event` receives every menu click, so one per tray icon ran each toggle once per icon.
- Autostart: tray checkbox "Start with system" via `tauri-plugin-autostart` (untested on both OSes).
- `src/index.html`: the overlay page; Rust fills it with `render([[tooltip, rgba], ...])` (the tray icons' pixels) via `eval`.

## How battery is read (Windows)
- Enumerate paired devices with `DeviceInformation::FindAllAsyncAqsFilterAndAdditionalProperties` for both `BluetoothDevice` (classic) and `BluetoothLEDevice` selectors.
- Request property `{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2` (a byte, 0-100) and `System.Devices.Aep.IsConnected`.
- Classic devices (e.g. headsets) often have that property only on a service sub-device (Hands-Free AG): if missing, look it up on `DeviceInformationKind::Device` nodes with the same `System.Devices.ContainerId`. Checked on a Sony ULT WEAR.
- Device type comes from `Cod.Major/Minor` (classic) or `Le.Appearance.Category/Subcategory` (BLE), falling back to the name.
- DualSense / DualSense Edge never have that property: read their HID interface (same container, VID 054C) instead. Reading feature report 0x05 switches the controller to full 0x31 reports (as Steam/SDL do; old DirectInput-only games may lose input until it reconnects); it is sent once per connection (`SWITCHED`, untested), again only when no 0x31 report comes. Battery is the status byte at offset 54. Checked on a DualSense over Bluetooth.
- For BLE devices without that property, fall back to GATT Battery Service `0000180F` / characteristic `00002A19`.
- Devices that report nothing (or are disconnected) get no icon and no menu line. That is expected, not a bug.
- Call `RoInitialize(RO_INIT_MULTITHREADED)` at the start of the worker thread.

## Conventions
- Rust 2021, `cargo fmt` and `cargo clippy` clean before committing.
- Small commits, one concern each.
- No `Co-Authored-By: Claude` (or any Claude attribution) in commit messages or PRs; Leo wants commits to show only SeekGaming2012.
- Do not add dependencies without a reason; this is a small tray app.
- The user is Leo; keep explanations short and say plainly when something is untested.

## Status
Runs on Windows 11 (also developed there now: `cargo clippy`/`cargo test` and `npx tauri build --no-bundle` work natively, but only from a path without `'`, see Architecture). The CI installer installs to `%LOCALAPPDATA%\Bluebatt` and runs; `/S` installs silently (stop `bluebatt.exe` first, then start it again). Checked with real devices: Sony ULT WEAR (battery via container), Corsair K65 PLUS, DualSense (battery via HID report); device type, one icon per device, "Start with system" registry entry.
**Untested:** how the gamepad pictogram looks in the real tray, DualSense over USB (not supported), games losing input after the DualSense switches to full reports, the low-battery notification, autostart after a real login, the GATT fallback, the uninstall hook removing the autostart entry (`src-tauri/windows/hooks.nsh`), and icons coming back next to the clock after a reconnect. On Linux the BlueZ backend (zbus) lists real paired devices: checked once on this machine (found a disconnected MX Master 3S, so no battery value); a connected device with `Battery1` is untested. `cargo clippy`/`cargo test` pass on the Linux host. Non-Windows, non-Linux targets get the demo stub.
Local check on Linux needs an `llvm-rc` on PATH (tauri-winres); a no-op stub is enough because `cargo check` never links.
Known limits: GATT reads time out after 10 s (the stuck thread stays until the device answers; that device is skipped meanwhile, so at most one per device); dual-mode devices are deduped by Windows container ID (one physical device); devices with the same name get separate ids (`_2`, `_3` suffix) for their icon and low-battery alert. Tray icons are hidden, never removed, so Windows keeps their "always show" setting while the app runs. Windows keys that setting by exe path + icon number, and tray-icon numbers icons in creation order (Tauri exposes no GUID), so icons are created in a fixed slot order saved in `trays.txt` (app config dir, `%APPDATA%\com.leo.bluebatt` on Windows; one tray id per line, first-seen order); icons for earlier slots not shown yet are created hidden as placeholders. So each device keeps its number and setting across restarts (untested on Windows). On Leo's PC the file started with `main` (no device had a battery value at the first run), so the empty icon holds number 2, the one already shown on the taskbar; devices get the next numbers (K65 PLUS = 6, ULT WEAR = 8, same as before the slot file existed). Windows starts every new icon number behind the ^; switch it on once in Settings > Personalization > Taskbar > Other system tray icons (listed by tooltip, since icons are built with it), by dragging it out of the ^, or by setting `IsPromoted` = 1 (DWORD) on its entry under `HKCU\Control Panel\NotifyIconSettings` (match `ExecutablePath` + `UID`) and restarting Bluebatt. Done that way for 6 and 8 on Leo's PC; whether it showed them on the taskbar is not confirmed yet. The list only grows. Moving the exe resets all of them.
Next: confirm the untested items above on Windows.
