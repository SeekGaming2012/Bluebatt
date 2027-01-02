//! Reads paired Bluetooth devices and their battery level.

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Keyboard,
    Mouse,
    Headset,
    Gamepad,
}

impl Kind {
    /// Guess the device type from its name; None when nothing matches.
    pub fn from_name(name: &str) -> Option<Kind> {
        let n = name.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
        if has(&["keyboard", "k65", "k70"]) {
            Some(Kind::Keyboard)
        } else if has(&["mouse"]) {
            Some(Kind::Mouse)
        } else if has(&["headset", "headphone"]) {
            Some(Kind::Headset)
        } else if has(&["controller", "gamepad", "dualsense"]) {
            Some(Kind::Gamepad)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub name: String,
    /// None when it reports nothing or is not connected.
    pub battery: Option<u8>,
    /// None when the type is unknown.
    pub kind: Option<Kind>,
}

/// Levels read over GATT. Each read runs on its own thread, so a poll never waits for a device: it
/// takes the last level that came in.
#[cfg(any(windows, test))]
#[derive(Default)]
struct GattLevels {
    /// By device id: the last level and when it came.
    known: std::collections::HashMap<String, (u8, std::time::Instant)>,
    /// Devices with a read still running; a silent one can hold its read for long.
    reading: std::collections::HashSet<String>,
}

#[cfg(any(windows, test))]
impl GattLevels {
    /// How long a level stays when newer reads fail or hang on a device that is still connected.
    const KEEP: std::time::Duration = std::time::Duration::from_secs(120);

    /// False when a read of this device is still running: at most one thread per device.
    fn start(&mut self, id: &str) -> bool {
        self.reading.insert(id.into())
    }

    /// A failed read (None) leaves the last level alone.
    fn finish(&mut self, id: &str, level: Option<u8>, now: std::time::Instant) {
        self.reading.remove(id);
        if let Some(level) = level {
            self.known.insert(id.into(), (level, now));
        }
    }

    fn level(&self, id: &str, now: std::time::Instant) -> Option<u8> {
        let (level, at) = self.known.get(id)?;
        (now.duration_since(*at) < Self::KEEP).then_some(*level)
    }

    /// The device is off: no old level when it comes back.
    fn forget(&mut self, id: &str) {
        self.known.remove(id);
    }
}

#[cfg(windows)]
pub use win::{init_thread, read_devices, watch};

#[cfg(not(windows))]
pub fn init_thread() {}

/// Only Windows reports connects and disconnects; elsewhere they are seen at the next poll.
#[cfg(not(windows))]
pub fn watch(_: &std::sync::mpsc::Sender<()>) -> Vec<()> {
    vec![]
}

#[cfg(target_os = "linux")]
pub use linux::read_devices;

/// BlueZ over the system D-Bus: paired `org.bluez.Device1` objects, battery from `org.bluez.Battery1`.
#[cfg(target_os = "linux")]
mod linux {
    use super::{Device, Kind};
    use zbus::{blocking::fdo::ObjectManagerProxy, blocking::Connection, zvariant::OwnedValue};

    /// One system-bus connection for the whole run; dropped and reopened after any error.
    static CONN: std::sync::Mutex<Option<Connection>> = std::sync::Mutex::new(None);

    /// Returns an empty list when BlueZ or the system bus is unavailable.
    pub fn read_devices() -> Vec<Device> {
        let mut conn = CONN.lock().unwrap();
        if conn.is_none() {
            *conn = Connection::system().ok();
        }
        match conn.as_ref().map(try_read) {
            Some(Ok(devices)) => devices,
            _ => {
                *conn = None;
                vec![]
            }
        }
    }

    fn try_read(conn: &Connection) -> zbus::Result<Vec<Device>> {
        let objects = ObjectManagerProxy::builder(conn)
            .destination("org.bluez")?
            .path("/")?
            .build()?
            .get_managed_objects()?;
        // HashMap order changes every call; go by object path so same-named devices keep their
        // order (and ids/icons) each poll. The sort by name below is stable.
        let mut objects: Vec<_> = objects.into_iter().collect();
        objects.sort_by_key(|(path, _)| path.to_string());
        let mut out = Vec::new();
        for (_, ifaces) in &objects {
            let Some(dev) = ifaces.get("org.bluez.Device1") else {
                continue;
            };
            let get = |props: &std::collections::HashMap<String, OwnedValue>, k: &str| {
                props.get(k).cloned()
            };
            if !get(dev, "Paired")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false)
            {
                continue;
            }
            let name = get(dev, "Alias")
                .or_else(|| get(dev, "Name"))
                .and_then(|v| String::try_from(v).ok())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let connected = get(dev, "Connected")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            let battery = ifaces
                .get("org.bluez.Battery1")
                .and_then(|p| get(p, "Percentage"))
                .and_then(|v| u8::try_from(v).ok());
            // BlueZ's freedesktop icon name, e.g. "input-keyboard", "audio-headset".
            let kind = get(dev, "Icon")
                .and_then(|v| String::try_from(v).ok())
                .and_then(|i| match i.as_str() {
                    "input-keyboard" => Some(Kind::Keyboard),
                    "input-mouse" => Some(Kind::Mouse),
                    "input-gaming" => Some(Kind::Gamepad),
                    i if i.starts_with("audio-") => Some(Kind::Headset),
                    _ => None,
                })
                .or_else(|| Kind::from_name(&name));
            out.push(Device {
                name,
                // An old level of a device that is off: no icon for that.
                battery: battery.filter(|_| connected),
                kind,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

#[cfg(windows)]
mod win {
    use super::{Device, GattLevels, Kind};
    use windows::{
        core::{Interface, GUID, HSTRING},
        Devices::Bluetooth::{
            BluetoothCacheMode, BluetoothDevice, BluetoothLEDevice,
            GenericAttributeProfile::{
                GattCharacteristicUuids, GattCommunicationStatus, GattServiceUuids,
            },
        },
        Devices::Enumeration::{DeviceInformation, DeviceInformationKind, DeviceWatcher},
        Foundation::{IReference, TypedEventHandler},
        Storage::Streams::DataReader,
        Win32::Devices::HumanInterfaceDevice::HidD_GetFeature,
        Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE},
        Win32::Storage::FileSystem::{
            CreateFileW, ReadFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
        Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED},
    };
    use windows_collections::IIterable;

    const BATTERY_PROP: &str = "{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2";
    const CONNECTED_PROP: &str = "System.Devices.Aep.IsConnected";
    const CONTAINER_PROP: &str = "System.Devices.Aep.ContainerId";
    const COD_MAJOR: &str = "System.Devices.Aep.Bluetooth.Cod.Major";
    const COD_MINOR: &str = "System.Devices.Aep.Bluetooth.Cod.Minor";
    const LE_CATEGORY: &str = "System.Devices.Aep.Bluetooth.Le.Appearance.Category";
    const LE_SUBCATEGORY: &str = "System.Devices.Aep.Bluetooth.Le.Appearance.Subcategory";

    /// Call once at the start of every thread that uses WinRT.
    pub fn init_thread() {
        // Ignore the result: S_FALSE / RPC_E_CHANGED_MODE just mean it is already initialised.
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    }

    /// Sends on `tx` as soon as a paired device connects or disconnects. Stops when the returned
    /// watchers are dropped.
    pub fn watch(tx: &std::sync::mpsc::Sender<()>) -> Vec<DeviceWatcher> {
        [
            BluetoothDevice::GetDeviceSelectorFromPairingState(true),
            BluetoothLEDevice::GetDeviceSelectorFromPairingState(true),
        ]
        .into_iter()
        // One that fails is no loss: the regular polls still see everything.
        .filter_map(|selector| watch_one(&selector.ok()?, tx).ok())
        .collect()
    }

    fn watch_one(
        selector: &HSTRING,
        tx: &std::sync::mpsc::Sender<()>,
    ) -> windows::core::Result<DeviceWatcher> {
        // Only a change of a property asked for here is reported.
        let props: IIterable<HSTRING> = vec![HSTRING::from(CONNECTED_PROP)].into();
        let watcher =
            DeviceInformation::CreateWatcherAqsFilterAndAdditionalProperties(selector, &props)?;
        // Windows reports updates only when added, updated and removed all have a handler.
        let (added, updated, removed) = (tx.clone(), tx.clone(), tx.clone());
        watcher.Added(&TypedEventHandler::new(move |_, _| {
            let _ = added.send(());
            Ok(())
        }))?;
        watcher.Updated(&TypedEventHandler::new(move |_, _| {
            let _ = updated.send(());
            Ok(())
        }))?;
        watcher.Removed(&TypedEventHandler::new(move |_, _| {
            let _ = removed.send(());
            Ok(())
        }))?;
        watcher.Start()?;
        Ok(watcher)
    }

    pub fn read_devices() -> Vec<Device> {
        let mut all = enumerate(
            BluetoothDevice::GetDeviceSelectorFromPairingState(true),
            false,
        );
        all.extend(enumerate(
            BluetoothLEDevice::GetDeviceSelectorFromPairingState(true),
            true,
        ));
        let mut out = dedupe(all);
        // Windows does not promise a stable order; ids and redraws depend on it. Stable sort:
        // same names stay in device-id order from `enumerate`.
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// A dual-mode device is listed once as classic and once as LE, with the same container
    /// (physical device). Keep one entry per container, preferring one with a battery value; the
    /// type may be known to the other one only.
    pub(super) fn dedupe(all: Vec<(Option<GUID>, Device)>) -> Vec<Device> {
        let mut out: Vec<(Option<GUID>, Device)> = Vec::new();
        for (container, d) in all {
            match out.iter_mut().find(|(c, _)| c.is_some() && *c == container) {
                Some((_, kept)) => {
                    let kind = (kept.kind, d.kind);
                    if kept.battery.is_none() && d.battery.is_some() {
                        *kept = d;
                    }
                    kept.kind = kept.kind.or(kind.0).or(kind.1);
                }
                None => out.push((container, d)),
            }
        }
        out.into_iter().map(|(_, d)| d).collect()
    }

    fn enumerate(
        selector: windows::core::Result<HSTRING>,
        le: bool,
    ) -> Vec<(Option<GUID>, Device)> {
        let Ok(selector) = selector else {
            return vec![];
        };
        let keys = [
            BATTERY_PROP,
            CONNECTED_PROP,
            CONTAINER_PROP,
            COD_MAJOR,
            COD_MINOR,
            LE_CATEGORY,
            LE_SUBCATEGORY,
        ];
        let props: IIterable<HSTRING> = keys.map(HSTRING::from).to_vec().into();
        let found =
            DeviceInformation::FindAllAsyncAqsFilterAndAdditionalProperties(&selector, &props)
                .and_then(|op| op.get());
        let Ok(found) = found else { return vec![] };
        let mut found: Vec<DeviceInformation> = found.into_iter().collect();
        // By fixed device id, so same-named devices keep their order (and ids/icons) each poll;
        // read_devices' sort by name is stable.
        found.sort_by_key(|i| i.Id().map(|s| s.to_string()).unwrap_or_default());
        found
            .into_iter()
            .filter(|info| info.Name().is_ok_and(|n| !n.is_empty()))
            .map(|info| {
                let name = info.Name().map(|n| n.to_string()).unwrap_or_default();
                let p = info.Properties().ok();
                let get = |key: &str| p.as_ref().and_then(|p| p.Lookup(&HSTRING::from(key)).ok());
                let mut battery = get(BATTERY_PROP)
                    .and_then(|o| o.cast::<IReference<u8>>().ok())
                    .and_then(|r| r.Value().ok());
                let connected = get(CONNECTED_PROP)
                    .and_then(|o| o.cast::<IReference<bool>>().ok())
                    .and_then(|r| r.Value().ok())
                    .unwrap_or(false);
                let u16_prop = |key: &str| {
                    get(key)
                        .and_then(|o| o.cast::<IReference<u16>>().ok())
                        .and_then(|r| r.Value().ok())
                };
                let container = get(CONTAINER_PROP)
                    .and_then(|o| o.cast::<IReference<GUID>>().ok())
                    .and_then(|r| r.Value().ok());
                if !connected {
                    // A controller is back to short reports when it reconnects.
                    SWITCHED.lock().unwrap().retain(|c| Some(*c) != container);
                }
                // Classic headsets report battery on a service sub-device (Hands-Free), not here.
                if battery.is_none() && connected {
                    battery = container.as_ref().and_then(container_battery);
                }
                // Sony controllers only report battery in their own HID input report.
                if battery.is_none() && connected {
                    battery = container.as_ref().and_then(dualsense_battery);
                }
                if let (true, Ok(id)) = (le, info.Id()) {
                    if !connected {
                        GATT.lock().unwrap().forget(&id.to_string());
                    } else if battery.is_none() {
                        battery = gatt_level(id);
                    }
                }
                let kind = if le {
                    le_kind(u16_prop(LE_CATEGORY), u16_prop(LE_SUBCATEGORY))
                } else {
                    cod_kind(u16_prop(COD_MAJOR), u16_prop(COD_MINOR))
                };
                let device = Device {
                    kind: kind.or_else(|| Kind::from_name(&name)),
                    name,
                    // Windows can remember the level of a device that is off: no icon for that.
                    battery: battery.filter(|_| connected),
                };
                (container, device)
            })
            .collect()
    }

    /// Battery property on any PnP device node in the same container (e.g. "ULT WEAR Hands-Free AG").
    fn container_battery(container: &GUID) -> Option<u8> {
        let aqs = HSTRING::from(format!("System.Devices.ContainerId:=\"{{{container:?}}}\""));
        let props: IIterable<HSTRING> = vec![HSTRING::from(BATTERY_PROP)].into();
        let found = DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(
            &aqs,
            &props,
            DeviceInformationKind::Device,
        )
        .and_then(|op| op.get())
        .ok()?;
        found.into_iter().find_map(|info| {
            info.Properties()
                .ok()?
                .Lookup(&HSTRING::from(BATTERY_PROP))
                .ok()?
                .cast::<IReference<u8>>()
                .ok()?
                .Value()
                .ok()
        })
    }

    /// Classic Class of Device: major 4 = audio/video; major 5 = peripheral, where minor bits 4-5
    /// are 1 = keyboard, 2 = pointing device, and bits 0-3 are 1 = joystick, 2 = gamepad.
    pub(super) fn cod_kind(major: Option<u16>, minor: Option<u16>) -> Option<Kind> {
        let minor = minor.unwrap_or(0);
        match (major?, minor >> 4 & 3, minor & 0xF) {
            (4, _, _) => Some(Kind::Headset),
            (5, 1, _) => Some(Kind::Keyboard),
            (5, 2, _) => Some(Kind::Mouse),
            (5, _, 1 | 2) => Some(Kind::Gamepad),
            _ => None,
        }
    }

    /// LE appearance: category 15 = HID (sub 1 keyboard, 2 mouse, 3 joystick, 4 gamepad);
    /// 33 audio sink, 37 wearable audio.
    pub(super) fn le_kind(category: Option<u16>, sub: Option<u16>) -> Option<Kind> {
        match (category?, sub.unwrap_or(0)) {
            (15, 1) => Some(Kind::Keyboard),
            (15, 2) => Some(Kind::Mouse),
            (15, 3 | 4) => Some(Kind::Gamepad),
            (33 | 37, _) => Some(Kind::Headset),
            _ => None,
        }
    }

    /// A silent device would block a read forever, so read on a side thread and give up after 10 s.
    /// A timed-out thread stays until the device answers; while it does, that device (`key`) is
    /// skipped, so there is at most one stuck thread per device.
    fn with_timeout(key: String, read: impl FnOnce() -> Option<u8> + Send + 'static) -> Option<u8> {
        static PENDING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        {
            let mut pending = PENDING.lock().unwrap();
            if pending.contains(&key) {
                return None;
            }
            pending.push(key.clone());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            init_thread();
            let battery = read();
            PENDING.lock().unwrap().retain(|k| *k != key);
            let _ = tx.send(battery);
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .ok()
            .flatten()
    }

    static GATT: std::sync::LazyLock<std::sync::Mutex<GattLevels>> =
        std::sync::LazyLock::new(Default::default);

    /// The last level read over GATT; starts the next read, whose answer the next poll finds (3 s
    /// later after a connect, else 10 s).
    fn gatt_level(id: HSTRING) -> Option<u8> {
        let key = id.to_string();
        let mut gatt = GATT.lock().unwrap();
        let level = gatt.level(&key, std::time::Instant::now());
        if gatt.start(&key) {
            std::thread::spawn(move || {
                init_thread();
                let level = gatt_battery(&id);
                let now = std::time::Instant::now();
                GATT.lock().unwrap().finish(&key, level, now);
            });
        }
        level
    }

    /// GATT Battery Service 0x180F / Battery Level 0x2A19.
    fn gatt_battery(id: &HSTRING) -> Option<u8> {
        let dev = BluetoothLEDevice::FromIdAsync(id).ok()?.get().ok()?;
        // Service and characteristic lookups may come from Windows' cache (asking the device
        // again every poll costs radio time and its battery); only the value is read fresh.
        let svcs = dev
            .GetGattServicesForUuidWithCacheModeAsync(
                GattServiceUuids::Battery().ok()?,
                BluetoothCacheMode::Cached,
            )
            .ok()?
            .get()
            .ok()?;
        if svcs.Status().ok()? != GattCommunicationStatus::Success {
            return None;
        }
        let svc = svcs.Services().ok()?.GetAt(0).ok()?;
        let chars = svc
            .GetCharacteristicsForUuidWithCacheModeAsync(
                GattCharacteristicUuids::BatteryLevel().ok()?,
                BluetoothCacheMode::Cached,
            )
            .ok()?
            .get()
            .ok()?;
        let ch = chars.Characteristics().ok()?.GetAt(0).ok()?;
        let res = ch
            .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
            .ok()?
            .get()
            .ok()?;
        if res.Status().ok()? != GattCommunicationStatus::Success {
            return None;
        }
        DataReader::FromBuffer(&res.Value().ok()?)
            .ok()?
            .ReadByte()
            .ok()
    }

    /// DualSense (054C:0CE6) or DualSense Edge (054C:0DF2) HID interface in this container.
    fn dualsense_battery(container: &GUID) -> Option<u8> {
        let aqs = HSTRING::from(format!(
            "System.Devices.InterfaceClassGuid:=\"{{4D1E55B2-F16F-11CF-88CB-001111000030}}\" \
             AND System.Devices.InterfaceEnabled:=System.StructuredQueryType.Boolean#True \
             AND System.Devices.ContainerId:=\"{{{container:?}}}\" \
             AND System.DeviceInterface.Hid.VendorId:=1356 \
             AND (System.DeviceInterface.Hid.ProductId:=3302 OR System.DeviceInterface.Hid.ProductId:=3570)"
        ));
        let found = DeviceInformation::FindAllAsyncAqsFilter(&aqs)
            .and_then(|op| op.get())
            .ok()?;
        let path = found.GetAt(0).ok()?.Id().ok()?;
        let container = *container;
        with_timeout(path.to_string(), move || read_dualsense(container, &path))
    }

    /// Containers of controllers already switched to full reports: feature report 0x05 is sent once
    /// per connection, not every poll.
    static SWITCHED: std::sync::Mutex<Vec<GUID>> = std::sync::Mutex::new(Vec::new());

    /// Over Bluetooth the DualSense sends short reports (0x01, no battery) until feature report
    /// 0x05 is read; then it streams full 0x31 reports (Steam and SDL switch it the same way).
    fn read_dualsense(container: GUID, path: &HSTRING) -> Option<u8> {
        let switched = SWITCHED.lock().unwrap().contains(&container);
        let h = unsafe {
            CreateFileW(
                path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .ok()?;
        let mut feature = [0u8; 256];
        feature[0] = 0x05;
        // Some(level) once a full report arrived.
        let mut full = None;
        if switched
            || unsafe { HidD_GetFeature(h, feature.as_mut_ptr().cast(), feature.len() as u32) }
        {
            let mut buf = [0u8; 128];
            // Short reports from before the switch may still be queued.
            for _ in 0..20 {
                let mut n = 0;
                if unsafe { ReadFile(h, Some(&mut buf), Some(&mut n), None) }.is_err() {
                    break;
                }
                if buf[0] == 0x31 && n > 54 {
                    full = Some(dualsense_level(buf[54]));
                    break;
                }
            }
        }
        let _ = unsafe { CloseHandle(h) };
        if full.is_some() && !switched {
            SWITCHED.lock().unwrap().push(container);
        } else if full.is_none() && switched {
            // It reconnected between two polls (back to short reports): switch it again.
            SWITCHED.lock().unwrap().retain(|c| *c != container);
            return read_dualsense(container, path);
        }
        full.flatten()
    }

    /// Input report status byte: low nibble = level in tenths, high nibble = state
    /// (0 discharging, 1 charging, 2 full, else error). Same as Linux hid-playstation, but
    /// the middle of a step (10-19%) is rounded down: 15 would not count as low (`icon::LOW`).
    pub(super) fn dualsense_level(status: u8) -> Option<u8> {
        match status >> 4 {
            0 | 1 => Some(((status & 0x0F) * 10 + 4).min(100)),
            2 => Some(100),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Kind;

    #[test]
    fn kind_from_name() {
        for (n, k) in [
            ("Logitech K380 Keyboard", Some(Kind::Keyboard)),
            ("Corsair K70 RGB", Some(Kind::Keyboard)),
            ("CORSAIR K65", Some(Kind::Keyboard)),
            ("MX Master Mouse", Some(Kind::Mouse)),
            ("Arctis Headset", Some(Kind::Headset)),
            ("WH-1000XM4 Headphones", Some(Kind::Headset)),
            ("DualSense Wireless Controller", Some(Kind::Gamepad)),
            ("Galaxy Buds", None),
        ] {
            assert_eq!(Kind::from_name(n), k, "{n}");
        }
    }

    #[test]
    fn gatt_level_survives_failed_and_silent_reads() {
        use super::GattLevels;
        use std::time::{Duration, Instant};
        let (mut g, t) = (GattLevels::default(), Instant::now());
        let after = |s| t + Duration::from_secs(s);
        assert!(g.start("a"));
        assert_eq!(g.level("a", t), None); // nothing came yet
        g.finish("a", Some(70), t);
        // A failed read keeps the level, and the next one may start.
        assert!(g.start("a"));
        g.finish("a", None, after(10));
        assert_eq!(g.level("a", after(10)), Some(70));
        // A silent device keeps it too, with one read at a time; other devices are not held up.
        assert!(g.start("a"));
        assert!(!g.start("a"));
        assert!(g.start("b"));
        assert_eq!(g.level("a", after(119)), Some(70));
        // Not for good.
        assert_eq!(g.level("a", after(120)), None);
        // A late answer counts.
        g.finish("a", Some(60), after(130));
        assert_eq!(g.level("a", after(130)), Some(60));
        // Off: gone at once.
        g.forget("a");
        assert_eq!(g.level("a", after(130)), None);
    }

    #[cfg(windows)]
    #[test]
    fn dualsense_status_byte() {
        use super::win::dualsense_level;
        assert_eq!(dualsense_level(0x00), Some(4)); // discharging, lowest step
        assert!(dualsense_level(0x01) < Some(crate::icon::LOW)); // 10-19%: red icon and alert
        assert!(dualsense_level(0x02) >= Some(crate::icon::LOW + 5)); // 20-29%: alert re-armed
        assert_eq!(dualsense_level(0x07), Some(74));
        assert_eq!(dualsense_level(0x0A), Some(100)); // 10 tenths, capped
        assert_eq!(dualsense_level(0x13), Some(34)); // charging
        assert_eq!(dualsense_level(0x20), Some(100)); // full
        assert_eq!(dualsense_level(0xF0), None); // error state
    }

    /// Values as Windows reported them for real devices (ULT WEAR, K65 PLUS, DualSense).
    #[cfg(windows)]
    #[test]
    fn kind_from_windows_device_class() {
        use super::win::{cod_kind, le_kind};
        assert_eq!(cod_kind(Some(4), Some(1)), Some(Kind::Headset));
        assert_eq!(cod_kind(Some(5), Some(0x10)), Some(Kind::Keyboard));
        assert_eq!(cod_kind(Some(5), Some(0x20)), Some(Kind::Mouse));
        assert_eq!(cod_kind(Some(5), Some(2)), Some(Kind::Gamepad)); // DualSense
        assert_eq!(cod_kind(None, None), None);
        assert_eq!(le_kind(Some(15), Some(1)), Some(Kind::Keyboard));
        assert_eq!(le_kind(Some(15), Some(2)), Some(Kind::Mouse));
        assert_eq!(le_kind(Some(37), None), Some(Kind::Headset));
        assert_eq!(le_kind(Some(15), None), None);
    }

    #[cfg(windows)]
    #[test]
    fn dedupe_keeps_one_entry_per_device_with_battery() {
        use super::{win::dedupe, Device};
        use windows::core::GUID;
        let d = |name: &str, battery| Device {
            name: name.into(),
            battery,
            kind: None,
        };
        let (a, b) = (Some(GUID::from_u128(1)), Some(GUID::from_u128(2)));
        let got = dedupe(vec![
            (a, d("Sony classic", None)),
            (b, d("Mouse", Some(70))),
            (a, d("Sony LE", Some(30))),
            (a, d("Sony other", None)),
            (None, d("No id", Some(5))),
            (None, d("No id", Some(6))),
        ]);
        let names: Vec<_> = got.iter().map(|d| (d.name.as_str(), d.battery)).collect();
        assert_eq!(
            names,
            [
                ("Sony LE", Some(30)),
                ("Mouse", Some(70)),
                ("No id", Some(5)),
                ("No id", Some(6)),
            ]
        );
        // The type survives, whichever entry knew it.
        let typed = |kind, battery| Device {
            kind,
            ..d("Sony", battery)
        };
        let headset = Some(Kind::Headset);
        for (first, second) in [(headset, None), (None, headset)] {
            for (b1, b2) in [(None, Some(30)), (Some(30), None)] {
                let got = dedupe(vec![(a, typed(first, b1)), (a, typed(second, b2))]);
                assert_eq!(got, [typed(headset, Some(30))]);
            }
        }
    }
}
