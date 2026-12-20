use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

#[derive(Debug, Clone)]
pub struct PnpBatteryCandidate {
    pub instance_id: String,
    pub name: String,
    pub percent: u8,
}

#[cfg(windows)]
mod platform {
    use super::*;
    use anyhow::{anyhow, Result};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct SpDevInfoData {
        cb_size: u32,
        class_guid: Guid,
        dev_inst: u32,
        reserved: usize,
    }

    #[repr(C)]
    struct DevPropKey {
        fmtid: Guid,
        pid: u32,
    }

    const DIGCF_PRESENT: u32 = 0x0000_0002;
    const DIGCF_ALLCLASSES: u32 = 0x0000_0004;
    const DEVPROP_TYPE_BYTE: u32 = 0x0000_0003;
    const DEVPROP_TYPE_STRING: u32 = 0x0000_0012;

    const BATTERY_LEVEL_KEY: DevPropKey = DevPropKey {
        fmtid: Guid {
            data1: 0x104E_A319,
            data2: 0x6EE2,
            data3: 0x4701,
            data4: [0xBD, 0x47, 0x8D, 0xDB, 0xF4, 0x25, 0xBB, 0xE5],
        },
        pid: 2,
    };

    const FRIENDLY_NAME_KEY: DevPropKey = DevPropKey {
        fmtid: Guid {
            data1: 0xA45C_254E,
            data2: 0xDF1C,
            data3: 0x4EFD,
            data4: [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
        },
        pid: 14,
    };

    #[link(name = "setupapi")]
    unsafe extern "system" {
        fn SetupDiGetClassDevsW(
            class_guid: *const Guid,
            enumerator: *const u16,
            hwnd_parent: *mut c_void,
            flags: u32,
        ) -> *mut c_void;
        fn SetupDiEnumDeviceInfo(
            device_info_set: *mut c_void,
            member_index: u32,
            device_info_data: *mut SpDevInfoData,
        ) -> i32;
        fn SetupDiGetDevicePropertyW(
            device_info_set: *mut c_void,
            device_info_data: *const SpDevInfoData,
            property_key: *const DevPropKey,
            property_type: *mut u32,
            property_buffer: *mut u8,
            property_buffer_size: u32,
            required_size: *mut u32,
            flags: u32,
        ) -> i32;
        fn SetupDiGetDeviceInstanceIdW(
            device_info_set: *mut c_void,
            device_info_data: *const SpDevInfoData,
            device_instance_id: *mut u16,
            device_instance_id_size: u32,
            required_size: *mut u32,
        ) -> i32;
        fn SetupDiDestroyDeviceInfoList(device_info_set: *mut c_void) -> i32;
    }

    struct DeviceInfoSet(*mut c_void);

    impl Drop for DeviceInfoSet {
        fn drop(&mut self) {
            unsafe {
                let _ = SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }

    fn device_info_set() -> Result<DeviceInfoSet> {
        let handle = unsafe {
            SetupDiGetClassDevsW(
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_ALLCLASSES,
            )
        };
        if handle == -1isize as *mut c_void || handle.is_null() {
            return Err(anyhow!("Windows не смог перечислить PnP-устройства"));
        }
        Ok(DeviceInfoSet(handle))
    }

    unsafe fn read_byte_property(
        set: *mut c_void,
        info: &SpDevInfoData,
        key: &DevPropKey,
    ) -> Option<u8> {
        let mut property_type = 0u32;
        let mut value = 0u8;
        let mut required_size = 0u32;
        let ok = unsafe {
            SetupDiGetDevicePropertyW(
                set,
                info,
                key,
                &mut property_type,
                &mut value,
                size_of::<u8>() as u32,
                &mut required_size,
                0,
            )
        };
        (ok != 0 && property_type == DEVPROP_TYPE_BYTE && value <= 100).then_some(value)
    }

    unsafe fn read_string_property(
        set: *mut c_void,
        info: &SpDevInfoData,
        key: &DevPropKey,
    ) -> Option<String> {
        let mut property_type = 0u32;
        let mut buffer = [0u16; 512];
        let mut required_size = 0u32;
        let ok = unsafe {
            SetupDiGetDevicePropertyW(
                set,
                info,
                key,
                &mut property_type,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * size_of::<u16>()) as u32,
                &mut required_size,
                0,
            )
        };
        if ok == 0 || property_type != DEVPROP_TYPE_STRING {
            return None;
        }
        let length = buffer.iter().position(|ch| *ch == 0).unwrap_or(buffer.len());
        let value = String::from_utf16_lossy(&buffer[..length]);
        (!value.trim().is_empty()).then_some(value)
    }

    unsafe fn read_instance_id(set: *mut c_void, info: &SpDevInfoData) -> Option<String> {
        let mut buffer = [0u16; 512];
        let mut required_size = 0u32;
        let ok = unsafe {
            SetupDiGetDeviceInstanceIdW(
                set,
                info,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut required_size,
            )
        };
        if ok == 0 {
            return None;
        }
        let length = buffer.iter().position(|ch| *ch == 0).unwrap_or(buffer.len());
        let value = String::from_utf16_lossy(&buffer[..length]);
        (!value.trim().is_empty()).then_some(value)
    }

    fn enumerate() -> Result<Vec<PnpBatteryCandidate>> {
        let set = device_info_set()?;
        let mut found = Vec::new();

        for index in 0..8192u32 {
            let mut info = SpDevInfoData {
                cb_size: size_of::<SpDevInfoData>() as u32,
                class_guid: Guid {
                    data1: 0,
                    data2: 0,
                    data3: 0,
                    data4: [0; 8],
                },
                dev_inst: 0,
                reserved: 0,
            };

            if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut info) } == 0 {
                break;
            }

            let Some(percent) = (unsafe {
                read_byte_property(set.0, &info, &BATTERY_LEVEL_KEY)
            }) else {
                continue;
            };
            let Some(instance_id) = (unsafe { read_instance_id(set.0, &info) }) else {
                continue;
            };
            let name = unsafe {
                read_string_property(set.0, &info, &FRIENDLY_NAME_KEY)
            }
            .unwrap_or_else(|| "Устройство Windows с батареей".to_owned());

            found.push(PnpBatteryCandidate {
                instance_id,
                name,
                percent,
            });
        }

        found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(found)
    }

    pub fn scan_battery_devices() -> Result<Vec<PnpBatteryCandidate>> {
        enumerate()
    }

    pub fn read_battery_level(instance_id: &str) -> Option<u8> {
        enumerate().ok()?.into_iter()
            .find(|candidate| candidate.instance_id.eq_ignore_ascii_case(instance_id))
            .map(|candidate| candidate.percent)
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    use anyhow::{anyhow, Result};

    pub fn scan_battery_devices() -> Result<Vec<PnpBatteryCandidate>> {
        Err(anyhow!("Windows PnP BatteryLevel доступен только в Windows"))
    }

    pub fn read_battery_level(_instance_id: &str) -> Option<u8> {
        None
    }
}

pub use platform::{read_battery_level, scan_battery_devices};
