//! Reads paired Bluetooth devices and their battery level.

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub name: String,
    pub battery: Option<u8>,
    pub connected: bool,
}

#[cfg(not(windows))]
pub fn read_devices() -> Vec<Device> {
    let d = |name: &str, battery, connected| Device {
        name: name.into(),
        battery,
        connected,
    };
    vec![
        d("Demo Headphones", Some(82), true),
        d("Demo Mouse", Some(18), true),
        d("Demo Keyboard", None, false),
    ]
}

#[cfg(windows)]
pub use win::{init_thread, read_devices};

#[cfg(not(windows))]
pub fn init_thread() {}

#[cfg(windows)]
mod win {
    use super::Device;
    use windows::{
        core::{Interface, HSTRING},
        Devices::Bluetooth::{
            BluetoothCacheMode, BluetoothDevice, BluetoothLEDevice,
            GenericAttributeProfile::GattCommunicationStatus,
        },
        Devices::Enumeration::DeviceInformation,
        Foundation::IReference,
        Storage::Streams::DataReader,
        Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED},
    };
    use windows_collections::IIterable;

    const BATTERY_PROP: &str = "{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2";
    const CONNECTED_PROP: &str = "System.Devices.Aep.IsConnected";

    /// Call once at the start of every thread that uses WinRT.
    pub fn init_thread() {
        // Ignore the result: S_FALSE / RPC_E_CHANGED_MODE just mean it is already initialised.
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    }

    pub fn read_devices() -> Vec<Device> {
        let mut out = enumerate(
            BluetoothDevice::GetDeviceSelectorFromPairingState(true),
            false,
        );
        out.extend(enumerate(
            BluetoothLEDevice::GetDeviceSelectorFromPairingState(true),
            true,
        ));
        out
    }

    fn enumerate(selector: windows::core::Result<HSTRING>, le: bool) -> Vec<Device> {
        let Ok(selector) = selector else {
            return vec![];
        };
        let props: IIterable<HSTRING> =
            vec![HSTRING::from(BATTERY_PROP), HSTRING::from(CONNECTED_PROP)].into();
        let found =
            DeviceInformation::FindAllAsyncAqsFilterAndAdditionalProperties(&selector, &props)
                .and_then(|op| op.get());
        let Ok(found) = found else { return vec![] };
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
                if battery.is_none() && le && connected {
                    battery = info.Id().ok().and_then(gatt_battery_timeout);
                }
                Device {
                    name,
                    battery,
                    connected,
                }
            })
            .collect()
    }

    /// A silent device would block `.get()` forever, so read on a side thread and give up after 10 s.
    /// shortcut: a timed-out thread is leaked until the device answers, fine for a 60 s poll.
    fn gatt_battery_timeout(id: HSTRING) -> Option<u8> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            init_thread();
            let _ = tx.send(gatt_battery(&id));
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .ok()
            .flatten()
    }

    /// GATT Battery Service 0x180F / Battery Level 0x2A19.
    fn gatt_battery(id: &HSTRING) -> Option<u8> {
        let dev = BluetoothLEDevice::FromIdAsync(id).ok()?.get().ok()?;
        let svcs = dev
            .GetGattServicesForUuidWithCacheModeAsync(uuid16(0x180F), BluetoothCacheMode::Uncached)
            .ok()?
            .get()
            .ok()?;
        if svcs.Status().ok()? != GattCommunicationStatus::Success {
            return None;
        }
        let svc = svcs.Services().ok()?.GetAt(0).ok()?;
        let chars = svc
            .GetCharacteristicsForUuidWithCacheModeAsync(
                uuid16(0x2A19),
                BluetoothCacheMode::Uncached,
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

    fn uuid16(short: u32) -> windows::core::GUID {
        windows::core::GUID::from_u128(((short as u128) << 96) | 0x0000_1000_8000_0080_5F9B_34FB)
    }
}
