# Bluebatt

Windows system-tray app that shows the battery level of your Bluetooth devices.

Free and open source under the [MIT License](LICENSE).
Third-party licenses: see THIRD_PARTY_LICENSES.html (also included in the installer).

## Download
Get the installer (`.exe`) from the [latest release](https://github.com/SeekGaming2012/Bluebatt/releases/latest) and run it. Tested on Windows 11.

The installer is not signed, so Chrome may block the download and Windows may show a SmartScreen warning. New tray icons start behind the ^; drag them next to the clock to keep them visible.

## What it does
- One tray icon per connected device that reports a battery level: a Windows 11 style battery (green above 60%, yellow 15-60%, red below 15%) with a keyboard, mouse or headset pictogram and the percentage above it.
- A separate Bluebatt logo icon (Windows puts it behind the ^ at first) holds the menu: the devices with their battery %, plus "Start with system", "Refresh now" and "Quit". The battery icons have no menu. Beside a custom bar, a right-click on the devices there opens the same menu.
- Tray menu > "Show on second / custom taskbar" (checkbox): Windows only shows tray icons on the main taskbar, so this draws the same icons, same size and order, in your second monitor's taskbar next to its clock. If a custom bar such as [Smooth](https://github.com/fursonek/smooth) replaced the Windows taskbar, Bluebatt notices that by itself and adds your devices to the end of that bar instead, on the main and the second monitor ("No devices connected" while there are none):

  ![A keyboard at 69% in the Smooth bar](docs/smooth-island.png)

- A notification when a device drops below 15%, and again only after it was back at 20% or more.
- Checks every 10 seconds, and right away when a device connects or disconnects (Windows) or with "Refresh now".
- Only one copy runs at a time: starting Bluebatt again while it runs does nothing (its logo may be behind the ^).
- Devices that are disconnected or report no battery level are not shown; they come back at the next check after they reconnect. Some keyboards disconnect whenever you stop typing.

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
That is where the installer puts it (checked). Uninstalling also removes the "Start with system" entry (untested). If the path is missing, use Settings. Running via `npx tauri dev` installs nothing, so just quit from the tray menu.

## Start on startup
Tray menu > "Start with system" (checkbox, off by default). Windows: adds a Run registry entry for the current user. Linux: writes a `~/.config/autostart` entry. Untick to remove it. Enabling it from `npx tauri dev` registers the dev binary, so enable it from the installed app.

## Status
Runs on Windows 11: checked with a Sony ULT WEAR headset, a Corsair K65 PLUS keyboard and a DualSense controller (battery, device type, one icon each). "Start with system" registers correctly.
The NSIS installer from CI installs and runs (it is unsigned, so Windows Defender may flag it as a false positive).
Untested: the low-battery notification, autostart after a real login, and the GATT fallback with a real device.
