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

## Uninstall
Installed from the NSIS installer: Settings > Apps > Installed apps > Bluebatt > Uninstall. Or from a terminal (PowerShell):
```
& "$env:LOCALAPPDATA\Bluebatt\uninstall.exe"
```
That path is Tauri's default per-user install location and is untested. If it is missing, use Settings. Running via `npx tauri dev` installs nothing, so just quit from the tray menu.

## Status
First version written, type-checked for Windows from Linux only. Nothing has been run on Windows yet: device reading, tray, notifications and the installer are untested.
