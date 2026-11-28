# Bluebatt

Windows system-tray app that shows the battery level of your Bluetooth devices.

## What it does
- One tray icon per connected device that reports a battery level: a Windows 11 style battery (green above 60%, yellow 15-60%, red below 15%) with a keyboard, mouse or headset pictogram and the percentage above it.
- The tray menu lists those devices with their battery %, plus "Start with system", "Refresh now" and "Quit".
- Tray menu > "Show on screen": a small always-on-top panel listing every device's battery %. Drag it to any monitor (Windows only shows tray icons on the main one); it reopens where you left it. Untested on real hardware.
- A notification when a device drops below 15%.
- Checks every 10 seconds, or right away with "Refresh now".
- Devices that are disconnected or report no battery level are not shown.

## Stack
Rust + Tauri (tray app; its only window is the optional on-screen panel).

## How battery levels are read
- All devices: the Windows device property `{104EA319-6EE2-4701-BD47-8DDBF425BBE5}, 2`, read through WinRT `DeviceInformation` (the `windows` crate). Headsets often have it only on a sub-device (Hands-Free), which is found by the device's container ID.
- BLE devices without that property: GATT Battery Service (0x180F) / Battery Level (0x2A19).
- Some devices report nothing; those get no icon.

## Setup (run on Windows)
Prerequisites: Rust (rustup), Node.js 24, WebView2, and the "Desktop development with C++" workload from Visual Studio Build Tools (Rust on Windows needs the MSVC linker).
```
npm install
npx tauri dev
```
CI (`.github/workflows/build.yml`) builds the NSIS installer on every push and attaches it to releases on `v*` tags.

## Setup (Linux, run from source)
There is no Linux installer (the bundle target is NSIS). On Linux the app reads paired devices and their battery from BlueZ over D-Bus (`org.bluez.Device1` / `org.bluez.Battery1`). A device shows a percentage only while connected and only if BlueZ exposes `Battery1` for it. Debian/Ubuntu:
```
sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev libssl-dev libxdo-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
npm install
npx tauri dev
```
The build needs `libdbus-1-dev` for notifications. The tray icon needs a desktop with tray support (GNOME needs the AppIndicator extension).

## Uninstall (Linux)
Nothing is installed system-wide by the app. Quit from the tray menu, then:
```
rm -rf node_modules src-tauri/target     # inside the repo; or delete the whole clone
rustup self uninstall                    # only if you want Rust gone too
sudo apt remove libwebkit2gtk-4.1-dev libxdo-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev   # optional
```

## Uninstall (Windows)
Installed from the NSIS installer: Settings > Apps > Installed apps > Bluebatt > Uninstall. Or from a terminal (PowerShell):
```
& "$env:LOCALAPPDATA\Bluebatt\uninstall.exe"
```
That path is Tauri's default per-user install location and is untested. If it is missing, use Settings. Running via `npx tauri dev` installs nothing, so just quit from the tray menu.

## Start on startup
Tray menu > "Start with system" (checkbox, off by default). Windows: adds a Run registry entry for the current user. Linux: writes a `~/.config/autostart` entry. Untick to remove it. Enabling it from `npx tauri dev` registers the dev binary, so enable it from the installed app.

## Status
Runs on Windows 11: checked with a Sony ULT WEAR headset, a Corsair K65 PLUS keyboard and a DualSense controller (battery, device type, one icon each). "Start with system" registers correctly.
Untested: the low-battery notification, autostart after a real login, the GATT fallback with a real device, and the NSIS installer (the CI build is flagged by Windows Defender as a false positive because it is unsigned; building locally with `npx tauri build --no-bundle` works).
