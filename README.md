# Bluebatt

Windows system-tray app that shows the battery level of your Bluetooth devices.

## Goals
- One tray icon showing the lowest battery, or a pinned device's level.
- Tray menu or flyout listing every paired device with its battery %.
- Low-battery notification (default 20%) and refresh on connect or disconnect.

## Stack
Rust + Tauri (tray-only, no main window).

## How battery levels are read
- BLE devices: GATT Battery Service (0x180F) / Battery Level (0x2A19), via the `windows` crate (WinRT `Windows.Devices.Bluetooth`).
- Classic Bluetooth (HFP) devices: the Windows device property `{104EA319-6EE2-4701-BD47-8DDBF425BBE5}, 2`, via SetupAPI / PnP.
- Some devices report nothing. Plan to show "n/a" for those.

## Setup (run on Windows)
Prerequisites: Rust (rustup), Node.js 20, WebView2, and the "Desktop development with C++" workload from Visual Studio Build Tools (Rust on Windows needs the MSVC linker).
```
npm install
npx tauri dev
```
CI (`.github/workflows/build.yml`) builds the NSIS installer on every push and attaches it to releases on `v*` tags.

## Setup (Linux, dev only)
There is no Linux installer (the bundle target is NSIS). On Linux the app runs with three fake demo devices, which is useful for trying the tray, menu and icons. Debian/Ubuntu:
```
sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev libssl-dev libxdo-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
npm install
npx tauri dev
```
Untested: the package list follows the Tauri v2 docs plus `libdbus-1-dev` for notifications. Without `libdbus-1-dev` the build fails (that is what stopped host `cargo test` on the dev machine). The tray icon needs a desktop with tray support (GNOME needs the AppIndicator extension).

## Uninstall (Linux, dev only)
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

## Status
First version written, type-checked for Windows from Linux only. Nothing has been run on Windows yet: device reading, tray, notifications and the installer are untested.
