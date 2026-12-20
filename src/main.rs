#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

use anyhow::{anyhow, Context, Result};
use auto_launch::{AutoLaunchBuilder, WindowsEnableMode};
use directories::ProjectDirs;
use eframe::egui;
use hidapi::{HidApi, HidDevice, MAX_REPORT_DESCRIPTOR_SIZE};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fmt::Write as FmtWrite;
use std::fs::{self, OpenOptions};
use std::io::Write as IoWrite;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
mod taskbar_widget;
mod windows_pnp;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const APP_NAME: &str = "Hub-your-buttery";
const REPORT_BUFFER_SIZE: usize = 1024;
const FEATURE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct AppConfig {
    devices: Vec<SavedDevice>,
    autostart: bool,
    #[serde(default = "default_true")]
    sound_enabled: bool,
    sound_path: Option<String>,
}
fn default_true() -> bool { true }
impl Default for AppConfig {
    fn default() -> Self {
        Self { devices: Vec::new(), autostart: false, sound_enabled: true, sound_path: None }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedDevice {
    id: String, label: String, kind: DeviceKind, path: String, vendor_id: u16, product_id: u16,
    #[serde(default)]
    transport: DeviceTransport,
    #[serde(default)]
    battery_field: Option<HidBatteryField>,
    #[serde(skip)] battery: Option<u8>,
    #[serde(skip)] connected: bool,
    #[serde(skip)] battery_source: Option<String>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum ReportKind { Input, Feature }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
enum DeviceKind { Mouse, Headset, Other }

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
enum DeviceTransport {
    #[default]
    Hid,
    BluetoothLe,
    WindowsPnp,
}
#[derive(Debug, Clone)]
struct HidCandidate {
    path: String,
    product_name: String,
    manufacturer: String,
    vendor_id: u16,
    product_id: u16,
    interface_number: i32,
    usage_page: u16,
    usage: u16,
}
#[derive(Debug, Clone)]
struct ReportDefinition { report_id: Option<u8>, payload_length: usize }

#[derive(Debug, Clone, Default)]
struct ReportLayout {
    has_report_ids: bool,
    input_reports: Vec<ReportDefinition>,
    feature_reports: Vec<ReportDefinition>,
    battery_fields: Vec<HidBatteryField>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct HidBatteryField {
    kind: ReportKind,
    report_id: Option<u8>,
    report_length: usize,
    bit_offset: usize,
    bit_size: u8,
    logical_minimum: i32,
    logical_maximum: i32,
}

#[derive(Debug, Clone)]
struct BatteryUpdate {
    id: String,
    percent: Option<u8>,
    source: String,
    connected: bool,
}

#[derive(Debug, Clone)]
struct PnpCandidate {
    instance_id: String,
    name: String,
    percent: u8,
}

#[derive(Debug, Clone)]
struct BleCandidate { address: String, name: String }

#[derive(Debug)]
enum UiMessage {
    Candidates(Result<Vec<HidCandidate>, String>),
    AutoDetected(Result<Vec<HidCandidate>, String>),
    BleCandidates(Result<Vec<BleCandidate>, String>),
    PnpCandidates(Result<Vec<PnpCandidate>, String>),
    ChannelCheck(Result<(HidCandidate, ChannelCheckReport), String>),
    AutoBatteryScan(Result<AutoBatteryScanReport, String>),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppPage { Overview, Devices, Connect, Settings }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionMode { Usb, BluetoothLe, WindowsBattery }

#[derive(Debug, Clone, Default)]
struct AutoBatteryScanReport {
    checked_hid_interfaces: usize,
    devices: Vec<SavedDevice>,
    unsupported: Vec<String>,
    errors: Vec<String>,
}

#[derive(Debug, Default)]
struct ChannelCheckReport {
    input_report_count: usize,
    feature_report_count: usize,
    input_frames: usize,
    feature_reads: usize,
    layout: ReportLayout,
    battery_percent: Option<u8>,
    battery_field: Option<HidBatteryField>,
}

const BATTERY_LEVEL_UUID: uuid::Uuid = uuid::Uuid::from_u128(0x0000_2A19_0000_1000_8000_0080_5F9B_34FB);

fn scan_ble_candidates() -> Result<Vec<BleCandidate>> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()
        .context("Не удалось запустить BLE runtime")?;
    runtime.block_on(async {
        use btleplug::api::{Central, Manager as _, Peripheral as _, ScanFilter};
        use btleplug::platform::Manager;
        let manager = Manager::new().await.context("Не удалось инициализировать Bluetooth LE")?;
        let adapters = manager.adapters().await.context("Не удалось найти Bluetooth-адаптер")?;
        let Some(adapter) = adapters.into_iter().next() else {
            return Err(anyhow!("Bluetooth LE-адаптер не найден"));
        };
        adapter.start_scan(ScanFilter::default()).await.context("Не удалось начать BLE-сканирование")?;
        tokio::time::sleep(Duration::from_secs(6)).await;
        let peripherals = adapter.peripherals().await.context("Не удалось получить BLE-устройства")?;
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        for peripheral in peripherals {
            let address = peripheral.address().to_string();
            if !seen.insert(address.clone()) { continue; }
            let name = peripheral.properties().await.ok().flatten()
                .and_then(|properties| properties.local_name)
                .unwrap_or_else(|| "Bluetooth LE устройство".to_owned());
            found.push(BleCandidate { address, name });
        }
        let _ = adapter.stop_scan().await;
        found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(found)
    })
}

fn start_ble_monitor(profile: SavedDevice, sender: Sender<BatteryUpdate>) -> Result<()> {
    thread::Builder::new()
        .name(format!("ble-battery-{}", profile.id))
        .spawn(move || {
            use btleplug::api::{Central, Manager as _, Peripheral as _};
            use btleplug::platform::Manager;

            let runtime = match tokio::runtime::Builder::new_current_thread().enable_time().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    log_event("ERROR", &format!("BLE runtime: {error}"));
                    return;
                }
            };
            runtime.block_on(async move {
                let manager = match Manager::new().await {
                    Ok(manager) => manager,
                    Err(error) => {
                        log_event("ERROR", &format!("BLE manager: {error}"));
                        return;
                    }
                };

                loop {
                    let mut found = false;
                    if let Ok(adapters) = manager.adapters().await {
                        'adapters: for adapter in adapters {
                            let Ok(peripherals) = adapter.peripherals().await else { continue; };
                            let Some(peripheral) = peripherals.into_iter()
                                .find(|candidate| candidate.address().to_string().eq_ignore_ascii_case(&profile.path))
                            else { continue; };

                            found = true;
                            let connected = peripheral.is_connected().await.unwrap_or(false);
                            if !connected && peripheral.connect().await.is_err() {
                                let _ = sender.send(BatteryUpdate {
                                    id: profile.id.clone(),
                                    percent: None,
                                    source: "Bluetooth LE: устройство недоступно".to_owned(),
                                    connected: false,
                                });
                                break 'adapters;
                            }

                            if peripheral.discover_services().await.is_ok() {
                                let battery = peripheral.characteristics().into_iter()
                                    .find(|characteristic| characteristic.uuid == BATTERY_LEVEL_UUID);
                                if let Some(characteristic) = battery {
                                    match peripheral.read(&characteristic).await {
                                        Ok(data) => {
                                            let level = data.first().copied().filter(|value| *value <= 100);
                                            let _ = sender.send(BatteryUpdate {
                                                id: profile.id.clone(),
                                                percent: level,
                                                source: "Bluetooth GATT · 0x180F / 0x2A19".to_owned(),
                                                connected: true,
                                            });
                                        }
                                        Err(error) => {
                                            log_event("WARN", &format!("BLE Battery Level read failed: {error}"));
                                            let _ = sender.send(BatteryUpdate {
                                                id: profile.id.clone(),
                                                percent: None,
                                                source: "Bluetooth LE: ошибка чтения Battery Level".to_owned(),
                                                connected: true,
                                            });
                                        }
                                    }
                                } else {
                                    let _ = sender.send(BatteryUpdate {
                                        id: profile.id.clone(),
                                        percent: None,
                                        source: "Bluetooth LE: Battery Service не предоставлен".to_owned(),
                                        connected: true,
                                    });
                                }
                            }
                            break 'adapters;
                        }
                    }

                    if !found {
                        let _ = sender.send(BatteryUpdate {
                            id: profile.id.clone(),
                            percent: None,
                            source: "Bluetooth LE: устройство не найдено".to_owned(),
                            connected: false,
                        });
                    }
                    tokio::time::sleep(Duration::from_secs(20)).await;
                }
            });
        })
        .context("Не удалось запустить Bluetooth-монитор")?;
    Ok(())
}

fn scan_windows_batteries() -> Result<Vec<PnpCandidate>> {
    windows_pnp::scan_battery_devices()
        .map(|devices| devices.into_iter().map(|device| PnpCandidate {
            instance_id: device.instance_id,
            name: device.name,
            percent: device.percent,
        }).collect())
        .context("Не удалось прочитать Windows PnP BatteryLevel")
}

fn read_ble_battery_once(candidate: &BleCandidate) -> Result<Option<u8>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .context("Не удалось запустить BLE runtime")?;

    runtime.block_on(async {
        use btleplug::api::{Central, Manager as _, Peripheral as _};
        use btleplug::platform::Manager;

        let manager = Manager::new().await.context("Не удалось инициализировать Bluetooth LE")?;
        let adapters = manager.adapters().await.context("Не удалось найти Bluetooth-адаптер")?;

        for adapter in adapters {
            let Ok(peripherals) = adapter.peripherals().await else { continue; };
            let Some(peripheral) = peripherals.into_iter()
                .find(|device| device.address().to_string().eq_ignore_ascii_case(&candidate.address))
            else { continue; };

            let was_connected = peripheral.is_connected().await.unwrap_or(false);
            if !was_connected && peripheral.connect().await.is_err() {
                continue;
            }

            let result = if peripheral.discover_services().await.is_ok() {
                let characteristic = peripheral.characteristics().into_iter()
                    .find(|characteristic| characteristic.uuid == BATTERY_LEVEL_UUID);
                if let Some(characteristic) = characteristic {
                    peripheral.read(&characteristic).await.ok()
                        .and_then(|bytes| bytes.first().copied())
                        .filter(|value| *value <= 100)
                } else {
                    None
                }
            } else {
                None
            };

            if !was_connected {
                let _ = peripheral.disconnect().await;
            }
            return Ok(result);
        }
        Ok(None)
    })
}

fn scan_ble_battery_devices() -> Result<Vec<SavedDevice>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .context("Не удалось запустить BLE runtime")?;

    runtime.block_on(async {
        use btleplug::api::{Central, Manager as _, Peripheral as _, ScanFilter};
        use btleplug::platform::Manager;

        let manager = Manager::new().await.context("Не удалось инициализировать Bluetooth LE")?;
        let adapters = manager.adapters().await.context("Не удалось найти Bluetooth-адаптер")?;
        let mut found = Vec::new();
        let mut seen = HashSet::new();

        for adapter in adapters {
            adapter.start_scan(ScanFilter::default()).await
                .context("Не удалось начать Bluetooth LE-сканирование")?;
            tokio::time::sleep(Duration::from_secs(5)).await;

            let peripherals = adapter.peripherals().await
                .context("Не удалось получить Bluetooth LE-устройства")?;
            for peripheral in peripherals {
                let address = peripheral.address().to_string();
                if !seen.insert(address.to_ascii_lowercase()) { continue; }

                let name = peripheral.properties().await.ok().flatten()
                    .and_then(|properties| properties.local_name)
                    .unwrap_or_else(|| "Bluetooth LE устройство".to_owned());
                let candidate = BleCandidate { address, name };

                let was_connected = peripheral.is_connected().await.unwrap_or(false);
                if !was_connected && peripheral.connect().await.is_err() {
                    continue;
                }

                let percent = if peripheral.discover_services().await.is_ok() {
                    let characteristic = peripheral.characteristics().into_iter()
                        .find(|characteristic| characteristic.uuid == BATTERY_LEVEL_UUID);
                    if let Some(characteristic) = characteristic {
                        peripheral.read(&characteristic).await.ok()
                            .and_then(|bytes| bytes.first().copied())
                            .filter(|value| *value <= 100)
                    } else {
                        None
                    }
                } else {
                    None
                };

                if !was_connected {
                    let _ = peripheral.disconnect().await;
                }

                if let Some(percent) = percent {
                    found.push(make_ble_saved_device(candidate, percent));
                }
            }

            let _ = adapter.stop_scan().await;
        }

        Ok(found)
    })
}

fn guess_device_kind(name: &str) -> DeviceKind {
    let value = name.to_ascii_lowercase();
    if value.contains("mouse") || value.contains("mice") || value.contains("crush") {
        DeviceKind::Mouse
    } else if value.contains("head") || value.contains("buds") || value.contains("ear")
        || value.contains("zone") || value.contains("audio") {
        DeviceKind::Headset
    } else {
        DeviceKind::Other
    }
}

fn make_pnp_saved_device(candidate: PnpCandidate) -> SavedDevice {
    let id = format!("pnp-{:016x}", candidate.instance_id.to_lowercase().bytes()
        .fold(0xcbf29ce484222325u64, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x100000001b3)));
    SavedDevice {
        id,
        label: candidate.name.clone(),
        kind: guess_device_kind(&candidate.name),
        path: candidate.instance_id,
        vendor_id: 0,
        product_id: 0,
        transport: DeviceTransport::WindowsPnp,
        battery_field: None,
        battery: Some(candidate.percent),
        connected: true,
        battery_source: Some("Windows PnP · DEVPKEY_Device_BatteryLevel".to_owned()),
    }
}

fn make_ble_saved_device(candidate: BleCandidate, percent: u8) -> SavedDevice {
    SavedDevice {
        id: format!("ble-{}", candidate.address.replace(':', "")),
        label: candidate.name.clone(),
        kind: guess_device_kind(&candidate.name),
        path: candidate.address,
        vendor_id: 0,
        product_id: 0,
        transport: DeviceTransport::BluetoothLe,
        battery_field: None,
        battery: Some(percent),
        connected: true,
        battery_source: Some("Bluetooth GATT · 0x180F / 0x2A19".to_owned()),
    }
}

fn make_hid_saved_device(
    candidate: HidCandidate,
    field: HidBatteryField,
    percent: u8,
) -> SavedDevice {
    let id = format!("{:04x}{:04x}-{:016x}",
        candidate.vendor_id,
        candidate.product_id,
        candidate.path.bytes().fold(0xcbf29ce484222325u64, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x100000001b3)));
    let name = candidate.product_name.clone();
    SavedDevice {
        id,
        label: name.clone(),
        kind: guess_device_kind(&name),
        path: candidate.path,
        vendor_id: candidate.vendor_id,
        product_id: candidate.product_id,
        transport: DeviceTransport::Hid,
        battery_field: Some(field),
        battery: Some(percent),
        connected: true,
        battery_source: Some("HID Battery Strength".to_owned()),
    }
}

fn automatic_battery_scan() -> Result<AutoBatteryScanReport> {
    let candidates = enumerate_hid_candidates()
        .context("Не удалось перечислить HID-интерфейсы")?;
    let mut report = AutoBatteryScanReport {
        checked_hid_interfaces: candidates.len(),
        ..Default::default()
    };

    // Probe each HID collection independently. No arbitrary byte matching,
    // output reports or vendor writes are used.
    let (sender, receiver) = mpsc::channel();
    for candidate in candidates {
        let tx = sender.clone();
        thread::spawn(move || {
            let result = probe_hid_battery(&candidate, Duration::from_millis(1100))
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send((candidate, result));
        });
    }
    drop(sender);

    for _ in 0..report.checked_hid_interfaces {
        let Ok((candidate, result)) = receiver.recv_timeout(Duration::from_secs(4)) else {
            report.errors.push("Одна из HID-проверок не завершилась вовремя.".to_owned());
            break;
        };
        match result {
            Ok(Some((field, percent))) => {
                report.devices.push(make_hid_saved_device(candidate, field, percent));
            }
            Ok(None) => {
                if is_dexp_gs_crush(&candidate) {
                    report.unsupported.push(format!(
                        "DEXP GS Crush · {:04X}:{:04X} · {}: устройство распознано, но проверенные источники не вернули подтверждённый процент. Не добавлено.",
                        candidate.vendor_id,
                        candidate.product_id,
                        dexp_connection_label(&candidate)
                    ));
                }
            }
            Err(error) => {
                if is_dexp_gs_crush(&candidate) {
                    report.unsupported.push(format!(
                        "DEXP GS Crush · {:04X}:{:04X} · интерфейс {}: {error}",
                        candidate.vendor_id, candidate.product_id, candidate.interface_number
                    ));
                }
            }
        }
    }

    // Windows battery properties are accepted only for an attached USB or
    // Bluetooth device instance, never for the host ACPI battery.
    match scan_windows_batteries() {
        Ok(devices) => {
            for candidate in devices {
                let id = candidate.instance_id.to_ascii_uppercase();
                let external_device = (id.contains("VID_") && id.contains("PID_"))
                    || id.starts_with("BTH");
                if external_device {
                    report.devices.push(make_pnp_saved_device(candidate));
                }
            }
        }
        Err(error) => report.errors.push(format!("Windows BatteryLevel: {error:#}")),
    }

    // BLE devices are only accepted when a one-shot read of the standard
    // Battery Level characteristic produced a valid percentage.
    match scan_ble_battery_devices() {
        Ok(devices) => report.devices.extend(devices),
        Err(error) => report.errors.push(format!("Bluetooth LE: {error:#}")),
    }

    // Collapse duplicate profiles for the same transport and physical identity.
    let mut seen = HashSet::new();
    report.devices.retain(|device| {
        let key = format!("{:?}:{}", device.transport, device.path.to_ascii_lowercase());
        seen.insert(key)
    });

    Ok(report)
}

fn start_pnp_monitor(profile: SavedDevice, sender: Sender<BatteryUpdate>) -> Result<()> {
    thread::Builder::new()
        .name(format!("pnp-battery-{}", profile.id))
        .spawn(move || loop {
            let percent = windows_pnp::read_battery_level(&profile.path);
            let update = BatteryUpdate {
                id: profile.id.clone(),
                percent,
                source: "Windows PnP · DEVPKEY_Device_BatteryLevel".to_owned(),
                connected: percent.is_some(),
            };
            if sender.send(update).is_err() {
                return;
            }
            thread::sleep(Duration::from_secs(15));
        })
        .context("Не удалось запустить монитор Windows PnP")?;
    Ok(())
}

fn log_path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("com", "Takusima", "HubYourButtery")
        .ok_or_else(|| anyhow!("Не удалось определить каталог данных"))?;
    let directory = dirs.data_local_dir().join("logs");
    fs::create_dir_all(&directory)?;
    Ok(directory.join("app.log"))
}

fn log_event(level: &str, message: &str) {
    let Ok(path) = log_path() else { return; };
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs()).unwrap_or_default();
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{timestamp} [{level}] {message}");
    }
}

fn diagnostics_report(config: &AppConfig) -> String {
    let mut report = format!(
        "Hub-your-buttery {APP_VERSION}\nWindows device battery diagnostics\nGenerated at Unix time: {}\n\n",
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
    );
    for device in &config.devices {
        let transport = match device.transport {
            DeviceTransport::Hid => "USB / 2.4 GHz HID",
            DeviceTransport::BluetoothLe => "Bluetooth LE",
            DeviceTransport::WindowsPnp => "Windows PnP",
        };
        let kind = match device.kind {
            DeviceKind::Mouse => "Mouse",
            DeviceKind::Headset => "Headset",
            DeviceKind::Other => "Other",
        };
        let _ = writeln!(report, "Device: {}", device.label);
        let _ = writeln!(report, "Type: {kind}; transport: {transport}");
        if device.transport == DeviceTransport::Hid {
            let _ = writeln!(report, "VID:PID: {:04X}:{:04X}", device.vendor_id, device.product_id);
            let _ = writeln!(report, "HID Battery Strength field: {}", device.battery_field.is_some());
        }
        let _ = writeln!(report, "Connected: {}", device.connected);
        let _ = writeln!(report, "Battery: {}", device.battery.map(|value| format!("{value}%")).unwrap_or_else(|| "not reported".to_owned()));
        let _ = writeln!(report, "Source: {}", device.battery_source.as_deref().unwrap_or("not available"));
        report.push('\n');
    }
    report.push_str("Privacy: instance paths, Bluetooth addresses, serial numbers and raw HID paths are omitted.\n");
    report
}
#[cfg(windows)]
fn play_notification_sound(custom_path: Option<&str>) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn PlaySoundW(sound: *const u16, module: *mut std::ffi::c_void, flags: u32) -> i32;
    }
    const SND_ASYNC: u32 = 0x0001;
    const SND_NODEFAULT: u32 = 0x0002;
    const SND_ALIAS: u32 = 0x0001_0000;
    const SND_FILENAME: u32 = 0x0002_0000;
    if let Some(path) = custom_path.filter(|value| !value.trim().is_empty()) {
        let wide: Vec<u16> = std::ffi::OsStr::new(path).encode_wide().chain(Some(0)).collect();
        let ok = unsafe { PlaySoundW(wide.as_ptr(), std::ptr::null_mut(), SND_ASYNC | SND_NODEFAULT | SND_FILENAME) };
        if ok != 0 { return; }
    }
    let alias: Vec<u16> = "SystemAsterisk".encode_utf16().chain(Some(0)).collect();
    unsafe { let _ = PlaySoundW(alias.as_ptr(), std::ptr::null_mut(), SND_ASYNC | SND_NODEFAULT | SND_ALIAS); }
}

#[cfg(not(windows))]
fn play_notification_sound(_custom_path: Option<&str>) {}

fn config_path() -> Result<PathBuf> {
    let dirs=ProjectDirs::from("com","Takusima","HubYourButtery").ok_or_else(||anyhow!("Не удалось определить папку конфигурации"))?;
    fs::create_dir_all(dirs.config_dir())?;
    Ok(dirs.config_dir().join("devices.json"))
}
fn load_config(path:&PathBuf)->Result<AppConfig>{
    if !path.exists(){return Ok(AppConfig::default());}
    serde_json::from_slice(&fs::read(path).context("Не удалось прочитать devices.json")?).context("Некорректный devices.json")
}
fn save_config(path:&PathBuf,config:&AppConfig)->Result<()>{
    fs::write(path,serde_json::to_vec_pretty(config)?).context("Не удалось сохранить devices.json")
}
fn set_autostart(enabled:bool)->Result<()>{
    let exe=std::env::current_exe()?.to_string_lossy().to_string();
    let launcher=AutoLaunchBuilder::new().set_app_name(APP_NAME).set_app_path(&exe)
        .set_windows_enable_mode(WindowsEnableMode::CurrentUser).build().context("Не удалось подготовить автозапуск")?;
    if enabled {if !launcher.is_enabled()?{launcher.enable()?;}}
    else if launcher.is_enabled()?{launcher.disable()?;}
    Ok(())
}
fn is_standard_keyboard(page: u16, usage: u16) -> bool {
    page == 0x07 || (page == 0x01 && usage == 0x06)
}

fn enumerate_hid_candidates() -> Result<Vec<HidCandidate>> {
    let api = HidApi::new().context("HIDAPI не смогла перечислить устройства")?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for info in api.device_list() {
        // Keep Generic Desktop Mouse collections: some receivers expose battery data there.
        if is_standard_keyboard(info.usage_page(), info.usage()) {
            continue;
        }
        let path = info.path().to_string_lossy().into_owned();
        if path.is_empty() || !seen.insert(path.clone()) {
            continue;
        }
        out.push(HidCandidate {
            path,
            product_name: info.product_string().unwrap_or("HID устройство").to_owned(),
            manufacturer: info.manufacturer_string().unwrap_or("").to_owned(),
            vendor_id: info.vendor_id(),
            product_id: info.product_id(),
            interface_number: info.interface_number(),
            usage_page: info.usage_page(),
            usage: info.usage(),
        });
    }
    out.sort_by(|a, b| {
        a.product_name.cmp(&b.product_name)
            .then(a.vendor_id.cmp(&b.vendor_id))
            .then(a.product_id.cmp(&b.product_id))
    });
    Ok(out)
}

fn parse_signed(value: u32, size: usize) -> i32 {
    if size == 0 || size >= 4 {
        value as i32
    } else {
        let bits = size * 8;
        let sign_bit = 1u32 << (bits - 1);
        if value & sign_bit != 0 {
            (value | (!0u32 << bits)) as i32
        } else {
            value as i32
        }
    }
}

fn parse_report_descriptor(bytes: &[u8]) -> ReportLayout {
    #[derive(Clone, Copy, Default)]
    struct Global {
        usage_page: u32,
        logical_minimum: i32,
        logical_maximum: i32,
        report_size: usize,
        report_count: usize,
        report_id: u8,
    }
    #[derive(Default)]
    struct Local {
        usages: Vec<u32>,
        usage_minimum: Option<u32>,
        usage_maximum: Option<u32>,
    }

    let mut layout = ReportLayout::default();
    let mut global = Global::default();
    let mut global_stack = Vec::<Global>::new();
    let mut local = Local::default();
    let mut bit_lengths = BTreeMap::<(ReportKind, u8), usize>::new();
    let mut index = 0usize;

    while index < bytes.len() {
        let prefix = bytes[index];
        index += 1;

        if prefix == 0xFE {
            if index + 2 > bytes.len() { break; }
            let length = bytes[index] as usize;
            index = index.saturating_add(2 + length);
            continue;
        }

        let size = match prefix & 0x03 { 0 => 0, 1 => 1, 2 => 2, _ => 4 };
        if index + size > bytes.len() { break; }
        let mut value = 0u32;
        for offset in 0..size {
            value |= (bytes[index + offset] as u32) << (offset * 8);
        }
        index += size;

        let item_type = (prefix >> 2) & 0x03;
        let tag = (prefix >> 4) & 0x0F;

        match item_type {
            1 => {
                match tag {
                    0 => global.usage_page = value,
                    1 => global.logical_minimum = parse_signed(value, size),
                    2 => {
                        global.logical_maximum = if global.logical_minimum < 0 {
                            parse_signed(value, size)
                        } else {
                            value as i32
                        };
                    }
                    7 => global.report_size = value as usize,
                    8 => {
                        global.report_id = value as u8;
                        layout.has_report_ids = true;
                    }
                    9 => global.report_count = value as usize,
                    10 => global_stack.push(global),
                    11 => if let Some(saved) = global_stack.pop() { global = saved; },
                    _ => {}
                }
            }
            2 => match tag {
                0 => local.usages.push(value),
                1 => local.usage_minimum = Some(value),
                2 => local.usage_maximum = Some(value),
                _ => {}
            },
            0 => {
                let kind = match tag {
                    8 => Some(ReportKind::Input),
                    11 => Some(ReportKind::Feature),
                    _ => None,
                };

                if let Some(kind) = kind {
                    let flags = value;
                    let report_key = (kind, global.report_id);
                    let bit_offset = *bit_lengths.get(&report_key).unwrap_or(&0);
                    let item_bits = global.report_size.saturating_mul(global.report_count);

                    // HID Usage Tables: Generic Device Controls (0x06), Battery Strength (0x20).
                    // Trust only a descriptor-declared variable data field with a 0..100 logical range.
                    if flags & 0x01 == 0
                        && flags & 0x02 != 0
                        && global.usage_page == 0x06
                        && global.logical_minimum == 0
                        && global.logical_maximum == 100
                        && (1..=16).contains(&global.report_size)
                    {
                        let usage_index = local.usages.iter().position(|usage| {
                            let usage_page = if *usage > 0xFFFF { (*usage >> 16) & 0xFFFF } else { global.usage_page };
                            let usage_id = *usage & 0xFFFF;
                            usage_page == 0x06 && usage_id == 0x20
                        }).or_else(|| {
                            match (local.usage_minimum, local.usage_maximum) {
                                (Some(minimum), Some(maximum)) if minimum <= 0x20 && maximum >= 0x20 => Some((0x20 - minimum) as usize),
                                _ => None,
                            }
                        });

                        if let Some(usage_index) = usage_index.filter(|usage_index| *usage_index < global.report_count) {
                            let field_offset = bit_offset.saturating_add(usage_index * global.report_size);
                            layout.battery_fields.push(HidBatteryField {
                                kind,
                                report_id: layout.has_report_ids.then_some(global.report_id),
                                report_length: 0,
                                bit_offset: field_offset,
                                bit_size: global.report_size as u8,
                                logical_minimum: global.logical_minimum,
                                logical_maximum: global.logical_maximum,
                            });
                        }
                    }

                    *bit_lengths.entry(report_key).or_default() = bit_offset.saturating_add(item_bits);
                }
                local = Local::default();
            }
            _ => {}
        }
    }

    for ((kind, report_id), total_bits) in bit_lengths {
        let payload_length = total_bits.saturating_add(7) / 8;
        if payload_length == 0 || payload_length > REPORT_BUFFER_SIZE - 1 {
            continue;
        }
        let definition = ReportDefinition {
            report_id: layout.has_report_ids.then_some(report_id),
            payload_length,
        };
        match kind {
            ReportKind::Input => layout.input_reports.push(definition),
            ReportKind::Feature => layout.feature_reports.push(definition),
        }
    }

    for field in &mut layout.battery_fields {
        field.report_length = match field.kind {
            ReportKind::Input => layout.input_reports.iter().find(|r| r.report_id == field.report_id).map(|r| r.payload_length),
            ReportKind::Feature => layout.feature_reports.iter().find(|r| r.report_id == field.report_id).map(|r| r.payload_length),
        }.unwrap_or(0);
    }
    layout.battery_fields.retain(|field| field.report_length > 0);
    layout
}

fn read_report_layout(device: &HidDevice) -> ReportLayout {
    let mut descriptor = [0u8; MAX_REPORT_DESCRIPTOR_SIZE];
    match device.get_report_descriptor(&mut descriptor) {
        Ok(length) => parse_report_descriptor(&descriptor[..length]),
        Err(error) => {
            log_event("WARN", &format!("Could not read HID report descriptor: {error}"));
            ReportLayout::default()
        }
    }
}

fn extract_bits(data: &[u8], bit_offset: usize, bit_size: u8) -> Option<u32> {
    if bit_size == 0 || bit_size > 32 { return None; }
    let end = bit_offset.checked_add(bit_size as usize)?;
    if end > data.len().checked_mul(8)? { return None; }
    let mut value = 0u32;
    for bit in 0..bit_size as usize {
        let source_bit = bit_offset + bit;
        let set = (data[source_bit / 8] >> (source_bit % 8)) & 1;
        value |= (set as u32) << bit;
    }
    Some(value)
}

fn decode_battery_payload(field: &HidBatteryField, payload: &[u8]) -> Option<u8> {
    if payload.len() < field.report_length
        || field.logical_maximum <= field.logical_minimum
    {
        return None;
    }
    let raw = extract_bits(payload, field.bit_offset, field.bit_size)? as i32;
    if raw < field.logical_minimum || raw > field.logical_maximum {
        return None;
    }
    let range = (field.logical_maximum - field.logical_minimum) as i64;
    let scaled = ((raw - field.logical_minimum) as i64 * 100 + range / 2) / range;
    (0..=100).contains(&scaled).then_some(scaled as u8)
}

fn decode_hid_battery_report(
    field: &HidBatteryField,
    has_report_ids: bool,
    report: &[u8],
) -> Option<u8> {
    let payload = if has_report_ids {
        if report.first().copied() != field.report_id { return None; }
        report.get(1..)?
    } else {
        report
    };
    decode_battery_payload(field, payload)
}

fn decode_battery_report_fields(
    layout: &ReportLayout,
    kind: ReportKind,
    report: &[u8],
) -> Option<(HidBatteryField, u8)> {
    layout.battery_fields.iter()
        .filter(|field| field.kind == kind)
        .find_map(|field| decode_hid_battery_report(field, layout.has_report_ids, report)
            .map(|percent| (field.clone(), percent)))
}

fn probe_hid_battery(
    candidate: &HidCandidate,
    timeout: Duration,
) -> Result<Option<(HidBatteryField, u8)>> {
    let api = HidApi::new().context("Не удалось инициализировать HIDAPI")?;
    let path = CString::new(candidate.path.as_bytes()).context("Некорректный HID path")?;
    let device = api.open_path(&path).context("Не удалось открыть HID-интерфейс")?;
    let layout = read_report_layout(&device);

    if layout.battery_fields.is_empty() {
        return Ok(None);
    }

    let started = Instant::now();
    let mut next_feature_read = Instant::now();
    let mut input_available = !layout.input_reports.is_empty();
    let mut buffer = [0u8; REPORT_BUFFER_SIZE];

    while started.elapsed() < timeout {
        if input_available {
            match device.read_timeout(&mut buffer, 100) {
                Ok(length) if length > 0 => {
                    if let Some(value) = decode_battery_report_fields(
                        &layout,
                        ReportKind::Input,
                        &buffer[..length],
                    ) {
                        return Ok(Some(value));
                    }
                }
                Ok(_) => {}
                Err(_) => input_available = false,
            }
        }

        if Instant::now() >= next_feature_read {
            for definition in &layout.feature_reports {
                let mut feature = vec![0u8; definition.payload_length + 1];
                feature[0] = definition.report_id.unwrap_or(0);
                if let Ok(length) = device.get_feature_report(&mut feature) {
                    if length > 0 {
                        if let Some(value) = decode_battery_report_fields(
                            &layout,
                            ReportKind::Feature,
                            &feature[..length],
                        ) {
                            return Ok(Some(value));
                        }
                    }
                }
            }
            next_feature_read = Instant::now() + Duration::from_millis(150);
        }

        if !input_available {
            thread::sleep(Duration::from_millis(25));
        }
    }

    Ok(None)
}

fn is_dexp_gs_crush(candidate: &HidCandidate) -> bool {
    candidate.vendor_id == 0x1D57
        && matches!(candidate.product_id, 0xA001 | 0xA011)
}

fn dexp_connection_label(candidate: &HidCandidate) -> &'static str {
    if candidate.product_id == 0xA011 { "USB" } else { "2,4 ГГц ресивер" }
}

fn check_hid_channel(candidate: &HidCandidate) -> Result<ChannelCheckReport> {
    let api = HidApi::new().context("Не удалось инициализировать HIDAPI")?;
    let path = CString::new(candidate.path.as_bytes()).context("Некорректный HID path")?;
    let device = api.open_path(&path).context("Не удалось открыть выбранный HID-интерфейс")?;
    let layout = read_report_layout(&device);

    let mut report = ChannelCheckReport {
        input_report_count: layout.input_reports.len(),
        feature_report_count: layout.feature_reports.len(),
        layout,
        ..Default::default()
    };

    let started = Instant::now();
    let mut next_feature_read = Instant::now();
    let mut input_available = !report.layout.input_reports.is_empty();
    let mut buffer = [0u8; REPORT_BUFFER_SIZE];

    while started.elapsed() < Duration::from_secs(5) {
        if input_available {
            match device.read_timeout(&mut buffer, 150) {
                Ok(length) if length > 0 => {
                    report.input_frames += 1;
                    if report.battery_percent.is_none() {
                        if let Some((field, percent)) = decode_battery_report_fields(
                            &report.layout,
                            ReportKind::Input,
                            &buffer[..length],
                        ) {
                            report.battery_field = Some(field);
                            report.battery_percent = Some(percent);
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => input_available = false,
            }
        }

        if Instant::now() >= next_feature_read {
            for definition in &report.layout.feature_reports {
                let mut feature = vec![0u8; definition.payload_length + 1];
                feature[0] = definition.report_id.unwrap_or(0);
                if let Ok(length) = device.get_feature_report(&mut feature) {
                    if length > 0 {
                        report.feature_reads += 1;
                        if report.battery_percent.is_none() {
                            if let Some((field, percent)) = decode_battery_report_fields(
                                &report.layout,
                                ReportKind::Feature,
                                &feature[..length],
                            ) {
                                report.battery_field = Some(field);
                                report.battery_percent = Some(percent);
                            }
                        }
                    }
                }
            }
            next_feature_read = Instant::now() + Duration::from_millis(250);
        }

        if !input_available {
            thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(report)
}


fn channel_check_summary(candidate: &HidCandidate, report: &ChannelCheckReport) -> String {
    let channel = if report.input_frames > 0 {
        format!("Получено HID Input-отчётов: {}.", report.input_frames)
    } else if report.feature_reads > 0 {
        format!("Успешных чтений HID Feature: {}.", report.feature_reads)
    } else if report.input_report_count + report.feature_report_count > 0 {
        "Интерфейс найден, но во время проверки не получил данных. Для входящих отчётов пошевели мышью.".to_owned()
    } else {
        "Интерфейс открыт, но HID-отчёты не описаны.".to_owned()
    };

    let battery = match report.battery_percent {
        Some(percent) => format!("Получено реальное показание заряда: {percent}%."),
        None if report.layout.battery_fields.is_empty() =>
            "Стандартное поле Battery Strength не найдено; процент из этих отчётов читать нельзя.".to_owned(),
        None =>
            "Поле Battery Strength описано, но в этой проверке не удалось получить числовое значение.".to_owned(),
    };

    format!("{} · VID:PID {:04X}:{:04X} · интерфейс {}. {} {}",
        candidate.product_name, candidate.vendor_id, candidate.product_id,
        candidate.interface_number, channel, battery)
}

fn monitor_open_device(handle: &HidDevice, profile: &SavedDevice, sender: &Sender<BatteryUpdate>) {
    let Some(field) = profile.battery_field.as_ref() else { return; };
    let mut last_value = None;
    loop {
        let percent = match field.kind {
            ReportKind::Input => {
                let mut buffer = [0u8; REPORT_BUFFER_SIZE];
                match handle.read_timeout(&mut buffer, 1000) {
                    Ok(0) => continue,
                    Ok(length) => decode_hid_battery_report(field, field.report_id.is_some(), &buffer[..length]),
                    Err(_) => return,
                }
            }
            ReportKind::Feature => {
                let mut buffer = vec![0u8; field.report_length + 1];
                buffer[0] = field.report_id.unwrap_or(0);
                match handle.get_feature_report(&mut buffer) {
                    Ok(length) if length > 1 && length <= buffer.len() => {
                        decode_battery_payload(field, &buffer[1..length])
                    }
                    Ok(_) => None,
                    Err(_) => return,
                }
            }
        };

        if let Some(value) = percent {
            if last_value != Some(value) {
                let _ = sender.send(BatteryUpdate {
                    id: profile.id.clone(),
                    percent: Some(value),
                    source: "USB / 2,4 ГГц HID · Battery Strength".to_owned(),
                    connected: true,
                });
                log_event("INFO", &format!("HID battery update {:04X}:{:04X}: {value}%", profile.vendor_id, profile.product_id));
                last_value = Some(value);
            }
        }
        if field.kind == ReportKind::Feature {
            thread::sleep(FEATURE_POLL_INTERVAL);
        }
    }
}

fn start_monitor(profile: SavedDevice, sender: Sender<BatteryUpdate>) -> Result<()> {
    if profile.battery_field.is_none() {
        return Err(anyhow!("Для этого старого HID-профиля нет подтверждённого поля Battery Strength. Удали его и проверь устройство заново."));
    }
    thread::Builder::new()
        .name(format!("battery-{:04x}-{:04x}", profile.vendor_id, profile.product_id))
        .spawn(move || loop {
            let api = match HidApi::new() {
                Ok(api) => api,
                Err(error) => {
                    log_event("ERROR", &format!("HID enumeration failed: {error}"));
                    thread::sleep(Duration::from_secs(3));
                    continue;
                }
            };
            let path = match CString::new(profile.path.as_bytes()) {
                Ok(path) => path,
                Err(_) => return,
            };
            let handle = match api.open_path(&path) {
                Ok(handle) => handle,
                Err(_) => {
                    let _ = sender.send(BatteryUpdate {
                        id: profile.id.clone(),
                        percent: None,
                        source: "HID: устройство отключено или интерфейс недоступен".to_owned(),
                        connected: false,
                    });
                    thread::sleep(Duration::from_secs(3));
                    continue;
                }
            };

            let _ = sender.send(BatteryUpdate {
                id: profile.id.clone(),
                percent: None,
                source: "HID: устройство подключено, ожидаю Battery Strength".to_owned(),
                connected: true,
            });
            monitor_open_device(&handle, &profile, &sender);
            let _ = sender.send(BatteryUpdate {
                id: profile.id.clone(),
                percent: None,
                source: "HID: соединение потеряно".to_owned(),
                connected: false,
            });
            drop(handle);
            drop(api);
            thread::sleep(Duration::from_secs(2));
        })
        .context("Не удалось запустить монитор HID")?;
    Ok(())
}

fn open_log_file() -> Result<()> {
    let path = log_path()?;
    #[cfg(windows)]
    {
        Command::new("notepad.exe").arg(path).spawn()
            .context("Не удалось открыть журнал в Блокноте")?;
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        return Err(anyhow!("Открытие журнала через Блокнот доступно только в Windows"));
    }
    Ok(())
}
struct HubApp {
    config: AppConfig,
    path: PathBuf,
    page: AppPage,
    connection_mode: ConnectionMode,
    candidates: Vec<HidCandidate>,
    selected: usize,
    kind: usize,
    label: String,
    channel_checking: bool,
    channel_check_result: Option<String>,
    pending_hid: Option<(HidCandidate, HidBatteryField, u8)>,
    pending_remove: Option<String>,
    ble_candidates: Vec<BleCandidate>,
    selected_ble: usize,
    ble_scanning: bool,
    pnp_candidates: Vec<PnpCandidate>,
    selected_pnp: usize,
    pnp_scanning: bool,
    auto_scanning: bool,
    auto_scan_report: Option<AutoBatteryScanReport>,
    known_paths: HashSet<String>,
    last_auto_scan: Instant,
    newly_detected: Vec<HidCandidate>,
    last_detected_count: usize,
    last_scan_at: Option<Instant>,
    status: String,
    battery_rx: Receiver<BatteryUpdate>,
    battery_tx: Sender<BatteryUpdate>,
    ui_rx: Receiver<UiMessage>,
    ui_tx: Sender<UiMessage>,
    monitor_started: HashSet<String>,
    taskbar_snapshot: Arc<Mutex<Vec<taskbar_widget::TaskbarEntry>>>,
    taskbar_actions: Receiver<taskbar_widget::TaskbarAction>,
    exiting: bool,
    window_hidden: bool,
}

impl HubApp {
    fn new(
        config: AppConfig,
        path: PathBuf,
        battery_rx: Receiver<BatteryUpdate>,
        battery_tx: Sender<BatteryUpdate>,
        taskbar_snapshot: Arc<Mutex<Vec<taskbar_widget::TaskbarEntry>>>,
        taskbar_actions: Receiver<taskbar_widget::TaskbarAction>,
    ) -> Self {
        let (ui_tx, ui_rx) = mpsc::channel();
        let initial = enumerate_hid_candidates().unwrap_or_default();
        let known_paths = initial.iter().map(|candidate| candidate.path.clone()).collect();
        let initial_count = initial.len();
        let mut app = Self {
            config,
            path,
            page: AppPage::Overview,
            connection_mode: ConnectionMode::Usb,
            candidates: initial,
            selected: 0,
            kind: 0,
            label: String::new(),
            channel_checking: false,
            channel_check_result: None,
            pending_hid: None,
            pending_remove: None,
            ble_candidates: Vec::new(),
            selected_ble: 0,
            ble_scanning: false,
            pnp_candidates: Vec::new(),
            selected_pnp: 0,
            pnp_scanning: false,
            auto_scanning: false,
            auto_scan_report: None,
            known_paths,
            last_auto_scan: Instant::now(),
            newly_detected: Vec::new(),
            last_detected_count: initial_count,
            last_scan_at: None,
            status: "Готово".to_owned(),
            battery_rx,
            battery_tx,
            ui_rx,
            ui_tx,
            monitor_started: HashSet::new(),
            taskbar_snapshot,
            taskbar_actions,
            exiting: false,
            window_hidden: false,
        };
        for device in app.config.devices.clone() {
            app.start_device_monitor(device);
        }
        app
    }

    fn selected_kind(&self) -> DeviceKind {
        match self.kind {
            0 => DeviceKind::Mouse,
            1 => DeviceKind::Headset,
            _ => DeviceKind::Other,
        }
    }

    fn start_device_monitor(&mut self, device: SavedDevice) {
        if self.monitor_started.insert(device.id.clone()) {
            let result = match device.transport {
                DeviceTransport::Hid => start_monitor(device, self.battery_tx.clone()),
                DeviceTransport::BluetoothLe => start_ble_monitor(device, self.battery_tx.clone()),
                DeviceTransport::WindowsPnp => start_pnp_monitor(device, self.battery_tx.clone()),
            };
            if let Err(error) = result {
                self.status = format!("Не удалось запустить мониторинг: {error:#}");
                log_event("ERROR", &format!("Monitor startup failed: {error:#}"));
            }
        }
    }

    fn play_sound(&self) {
        if self.config.sound_enabled {
            play_notification_sound(self.config.sound_path.as_deref());
        }
    }

    fn scan_bluetooth(&mut self) {
        if self.ble_scanning { return; }
        self.ble_scanning = true;
        self.status = "Поиск Bluetooth LE-устройств…".to_owned();
        let tx = self.ui_tx.clone();
        thread::spawn(move || {
            let result = scan_ble_candidates().map_err(|error| format!("{error:#}"));
            let _ = tx.send(UiMessage::BleCandidates(result));
        });
    }

    fn add_ble_device(&mut self) {
        let Some(candidate) = self.ble_candidates.get(self.selected_ble).cloned() else {
            self.status = "Сначала выбери Bluetooth LE-устройство".to_owned();
            return;
        };
        if self.config.devices.iter().any(|device| {
            device.transport == DeviceTransport::BluetoothLe && device.path.eq_ignore_ascii_case(&candidate.address)
        }) {
            self.status = "Это Bluetooth LE-устройство уже добавлено".to_owned();
            return;
        }
        let id = format!("ble-{}", candidate.address.replace(':', ""));
        let device = SavedDevice {
            id,
            label: if self.label.trim().is_empty() { candidate.name } else { self.label.trim().to_owned() },
            kind: self.selected_kind(),
            path: candidate.address,
            vendor_id: 0,
            product_id: 0,
            transport: DeviceTransport::BluetoothLe,
            battery_field: None,
            battery: None,
            connected: false,
            battery_source: None,
        };
        self.config.devices.push(device.clone());
        self.save();
        self.start_device_monitor(device);
        self.play_sound();
        self.status = "Устройство добавлено. Жду стандартный Battery Service 0x180F / 0x2A19.".to_owned();
    }

    fn scan_windows_batteries(&mut self) {
        if self.pnp_scanning { return; }
        self.pnp_scanning = true;
        self.status = "Поиск устройств с батарейным свойством Windows…".to_owned();
        let tx = self.ui_tx.clone();
        thread::spawn(move || {
            let result = scan_windows_batteries().map_err(|error| format!("{error:#}"));
            let _ = tx.send(UiMessage::PnpCandidates(result));
        });
    }

    fn add_pnp_device(&mut self) {
        let Some(candidate) = self.pnp_candidates.get(self.selected_pnp).cloned() else {
            self.status = "Сначала найди устройство Windows с батарейным свойством".to_owned();
            return;
        };
        if self.config.devices.iter().any(|device| {
            device.transport == DeviceTransport::WindowsPnp && device.path.eq_ignore_ascii_case(&candidate.instance_id)
        }) {
            self.status = "Это PnP-устройство уже добавлено".to_owned();
            return;
        }
        let id = format!("pnp-{:016x}", candidate.instance_id.to_lowercase().bytes()
            .fold(0xcbf29ce484222325u64, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x100000001b3)));
        let device = SavedDevice {
            id,
            label: if self.label.trim().is_empty() { candidate.name } else { self.label.trim().to_owned() },
            kind: self.selected_kind(),
            path: candidate.instance_id,
            vendor_id: 0,
            product_id: 0,
            transport: DeviceTransport::WindowsPnp,
            battery_field: None,
            battery: Some(candidate.percent),
            connected: true,
            battery_source: Some("Windows PnP · DEVPKEY_Device_BatteryLevel".to_owned()),
        };
        self.config.devices.push(device.clone());
        self.save();
        self.start_device_monitor(device);
        self.play_sound();
        self.status = format!("Устройство добавлено. Windows сообщает {}%.", candidate.percent);
    }

    fn start_auto_battery_scan(&mut self) {
        if self.auto_scanning { return; }
        self.auto_scanning = true;
        self.auto_scan_report = None;
        self.status = "Автоматически проверяю все HID-, Bluetooth- и Windows-источники батареи…".to_owned();
        let tx = self.ui_tx.clone();
        thread::spawn(move || {
            let result = automatic_battery_scan().map_err(|error| format!("{error:#}"));
            let _ = tx.send(UiMessage::AutoBatteryScan(result));
        });
    }

    fn finish_auto_battery_scan(&mut self, report: AutoBatteryScanReport) {
        let mut added = 0usize;
        let mut duplicates = 0usize;

        for device in report.devices.iter().cloned() {
            // A profile is eligible only when the discovery pass has a fresh
            // device-reported percentage. Never persist an empty battery row.
            if device.battery.is_none_or(|value| value > 100) {
                continue;
            }

            let duplicate = self.config.devices.iter().any(|existing| {
                existing.transport == device.transport
                    && existing.path.eq_ignore_ascii_case(&device.path)
            });
            if duplicate {
                duplicates += 1;
                continue;
            }

            self.config.devices.push(device.clone());
            self.start_device_monitor(device);
            added += 1;
        }

        if added > 0 {
            self.save();
            self.play_sound();
        }

        let unsupported_count = report.unsupported.len();
        self.status = if added > 0 {
            format!("Автопоиск завершён: добавлено устройств с реальным зарядом — {added}.")
        } else {
            "Автопоиск завершён: подтверждённых источников заряда не найдено. Ничего не добавлено.".to_owned()
        };
        if duplicates > 0 {
            self.status.push_str(&format!(" Уже были в списке: {duplicates}."));
        }
        if unsupported_count > 0 {
            self.status.push_str(&format!(" Не удалось подтвердить заряд для устройств: {unsupported_count}."));
        }

        self.auto_scan_report = Some(report);
    }

    fn save(&mut self) {
        if let Err(error) = save_config(&self.path, &self.config) {
            self.status = format!("Не удалось сохранить настройки: {error:#}");
            log_event("ERROR", &format!("Configuration save failed: {error:#}"));
        }
    }

    fn refresh_devices(&mut self) {
        self.status = "Поиск HID-интерфейсов…".to_owned();
        self.pending_hid = None;
        self.channel_check_result = None;
        let tx = self.ui_tx.clone();
        thread::spawn(move || {
            let result = enumerate_hid_candidates().map_err(|error| format!("{error:#}"));
            let _ = tx.send(UiMessage::Candidates(result));
        });
    }

    fn begin_channel_check(&mut self) {
        let Some(candidate) = self.candidates.get(self.selected).cloned() else {
            self.status = "Сначала найди HID-интерфейсы приёмника.".to_owned();
            return;
        };
        self.channel_checking = true;
        self.pending_hid = None;
        self.channel_check_result = None;
        self.status = "Проверяю HID-канал. Во время проверки пошевели мышью или нажми кнопку.".to_owned();
        let sender = self.ui_tx.clone();
        thread::spawn(move || {
            let result = check_hid_channel(&candidate)
                .map(|report| (candidate, report))
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(UiMessage::ChannelCheck(result));
        });
    }

    fn add_checked_hid_device(&mut self) {
        let Some((candidate, battery_field, battery_percent)) = self.pending_hid.clone() else {
            self.status = "Сначала проверь HID-интерфейс и найди Battery Strength.".to_owned();
            return;
        };
        if self.config.devices.iter().any(|device| device.transport == DeviceTransport::Hid && device.path == candidate.path) {
            self.status = "Этот HID-интерфейс уже добавлен.".to_owned();
            return;
        }
        let id = format!("{:04x}{:04x}-{:016x}", candidate.vendor_id, candidate.product_id,
            candidate.path.bytes().fold(0xcbf29ce484222325u64, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x100000001b3)));
        let label = if self.label.trim().is_empty() { candidate.product_name.clone() } else { self.label.trim().to_owned() };
        let device = SavedDevice {
            id,
            label,
            kind: self.selected_kind(),
            path: candidate.path,
            vendor_id: candidate.vendor_id,
            product_id: candidate.product_id,
            transport: DeviceTransport::Hid,
            battery_field: Some(battery_field),
            battery: Some(battery_percent),
            connected: true,
            battery_source: Some("HID Battery Strength".to_owned()),
        };
        self.config.devices.push(device.clone());
        self.save();
        self.start_device_monitor(device);
        self.play_sound();
        self.pending_hid = None;
        self.label.clear();
        self.status = "Устройство сохранено. Заряд будет показываться только при чтении поля Battery Strength.".to_owned();
        self.page = AppPage::Devices;
    }
}
fn apply_ui_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.window_fill = egui::Color32::from_rgb(18, 18, 27);
    style.visuals.panel_fill = egui::Color32::from_rgb(22, 21, 32);
    style.visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(31, 30, 43);
    style.visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(43, 41, 58);
    style.visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(66, 54, 91);
    style.visuals.widgets.active.bg_fill = egui::Color32::from_rgb(91, 67, 126);
    style.visuals.selection.bg_fill = egui::Color32::from_rgb(103, 75, 145);
    style.visuals.override_text_color = Some(egui::Color32::from_rgb(235, 233, 243));
    style.spacing.item_spacing = egui::vec2(10.0, 10.0);
    style.spacing.button_padding = egui::vec2(12.0, 7.0);
    style.text_styles.insert(egui::TextStyle::Heading,
        egui::FontId::new(22.0, egui::FontFamily::Proportional));
    style.text_styles.insert(egui::TextStyle::Body,
        egui::FontId::new(15.0, egui::FontFamily::Proportional));
    style.text_styles.insert(egui::TextStyle::Button,
        egui::FontId::new(14.0, egui::FontFamily::Proportional));
    style.text_styles.insert(egui::TextStyle::Small,
        egui::FontId::new(12.0, egui::FontFamily::Proportional));
    ctx.set_style_of(egui::Theme::Dark, style);
}

fn primary_action(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let selection = ui.visuals().selection;
    let button = egui::Button::new(
        egui::RichText::new(label).color(selection.stroke.color)
    ).fill(selection.bg_fill);
    ui.add_enabled(enabled, button)
}

fn section_intro(ui: &mut egui::Ui, title: &str, description: &str) {
    ui.heading(title);
    ui.label(egui::RichText::new(description).color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
    ui.add_space(8.0);
}

impl HubApp {
    fn show_overview(&mut self, ui: &mut egui::Ui) {
        section_intro(ui, "Обзор", "Состояние батареи и подключения устройств.");

        let device_count = self.config.devices.len();
        let reading_count = self.config.devices.iter().filter(|device| device.battery.is_some()).count();
        let average = {
            let values: Vec<u8> = self.config.devices.iter().filter_map(|device| device.battery).collect();
            if values.is_empty() { None } else {
                Some(values.iter().map(|value| *value as u16).sum::<u16>() as usize / values.len())
            }
        };

        ui.horizontal(|ui| {
            ui.group(|ui| {
                ui.set_min_width(132.0);
                ui.label(egui::RichText::new("УСТРОЙСТВА").small().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                ui.heading(device_count.to_string());
                ui.label("в списке");
            });
            ui.group(|ui| {
                ui.set_min_width(132.0);
                ui.label(egui::RichText::new("С ПОКАЗАНИЕМ").small().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                ui.heading(reading_count.to_string());
                ui.label("получают заряд");
            });
            ui.group(|ui| {
                ui.set_min_width(132.0);
                ui.label(egui::RichText::new("СРЕДНИЙ ЗАРЯД").small().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                ui.heading(average.map(|value| format!("{value}%")).unwrap_or_else(|| "—".to_owned()));
                ui.label("по доступным данным");
            });
        });

        ui.add_space(16.0);
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.strong("Подключи первое устройство");
                    ui.label("Сначала проверим связь с приёмником, затем попробуем найти поле заряда.");
                    ui.label("Поддержка зависит от протокола конкретной модели.");
                });
                if primary_action(ui, "Добавить устройство", true).clicked() {
                    self.page = AppPage::Connect;
                    self.connection_mode = ConnectionMode::Usb;
                    self.refresh_devices();
                }
            });
        });

        if !self.config.devices.is_empty() {
            ui.add_space(16.0);
            ui.heading("Последние показания");
            for device in self.config.devices.iter().take(4) {
                ui.push_id(&device.id, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.strong(&device.label);
                            ui.label(match device.kind {
                                DeviceKind::Mouse => "Мышь",
                                DeviceKind::Headset => "Гарнитура",
                                DeviceKind::Other => "Другое устройство",
                            });
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.heading(device.battery.map(|value| format!("{value}%"))
                                .unwrap_or_else(|| "Нет данных".to_owned()));
                        });
                    });
                    ui.separator();
                });
            }
        }
    }

    fn show_devices(&mut self, ui: &mut egui::Ui) {
        section_intro(ui, "Устройства", "Сохранённые профили и последние полученные значения.");

        if self.config.devices.is_empty() {
            ui.group(|ui| {
                ui.strong("Список пока пуст");
                ui.label("Добавь мышь или гарнитуру через USB-приёмник либо Bluetooth LE.");
                if primary_action(ui, "Перейти к подключению", true).clicked() {
                    self.page = AppPage::Connect;
                    self.refresh_devices();
                }
            });
        } else {
            let devices = self.config.devices.clone();
            for device in devices {
                ui.push_id(&device.id, |ui| {
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.strong(&device.label);
                                let kind = match device.kind {
                                    DeviceKind::Mouse => "Мышь",
                                    DeviceKind::Headset => "Гарнитура",
                                    DeviceKind::Other => "Другое устройство",
                                };
                                let transport = match device.transport {
                                    DeviceTransport::Hid => "USB / 2,4 ГГц",
                                    DeviceTransport::BluetoothLe => "Bluetooth LE",
                                    DeviceTransport::WindowsPnp => "Windows Battery API",
                                };
                                ui.label(format!("{kind} · {transport}"));
                                if device.transport == DeviceTransport::Hid {
                                    ui.label(format!("VID {:04X} · PID {:04X}", device.vendor_id, device.product_id));
                                }
                                ui.label(if device.battery.is_some() {
                                    "Получено значение заряда"
                                } else if device.connected {
                                    "Подключено, заряд не предоставлен"
                                } else {
                                    "Нет данных о заряде"
                                });
                                ui.label(device.battery_source.as_deref().unwrap_or("Источник ещё не определён"));
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.heading(device.battery.map(|value| format!("{value}%"))
                                    .unwrap_or_else(|| "—".to_owned()));
                            });
                        });
                        ui.horizontal(|ui| {
                            if ui.button("Удалить из списка").clicked() {
                                self.pending_remove = Some(device.id.clone());
                            }
                        });
                    });
                });
            }
        }

        let mut confirm = false;
        let mut cancel = false;
        if let Some(id) = self.pending_remove.clone() {
            let name = self.config.devices.iter().find(|device| device.id == id)
                .map(|device| device.label.clone()).unwrap_or_else(|| "устройство".to_owned());
            egui::Window::new("Удаление устройства")
                .id(egui::Id::new("remove-device-confirm"))
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.label(format!("Убрать «{name}» из списка?"));
                    ui.label("Профиль мониторинга будет удалён из настроек приложения.");
                    ui.horizontal(|ui| {
                        if ui.button("Удалить устройство").clicked() { confirm = true; }
                        if ui.button("Отмена").clicked() { cancel = true; }
                    });
                });
        }
        if confirm {
            if let Some(id) = self.pending_remove.take() {
                self.config.devices.retain(|device| device.id != id);
                self.monitor_started.remove(&id);
                self.save();
            }
        } else if cancel {
            self.pending_remove = None;
        }
    }

    fn show_connect(&mut self, ui: &mut egui::Ui) {
        section_intro(
            ui,
            "Автоматическое подключение",
            "Программа сама перебирает интерфейсы и проверяет источники заряда. Ручной выбор HID-интерфейса не нужен.",
        );

        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.strong("Поиск устройств с реальным зарядом");
                    ui.label("Проверяются HID Battery Strength, Bluetooth Battery Level и Windows BatteryLevel.");
                    ui.label("В список попадут только устройства, от которых удалось получить процент 0–100.");
                });
                if primary_action(ui, "Начать автоматический поиск", !self.auto_scanning).clicked() {
                    self.start_auto_battery_scan();
                }
                if self.auto_scanning {
                    ui.spinner();
                }
            });
            if self.auto_scanning {
                ui.label("Проверяю все обнаруженные интерфейсы. Обычные HID-данные мыши не считаются зарядом.");
            }
        });

        if let Some(report) = &self.auto_scan_report {
            ui.add_space(12.0);
            ui.heading("Результат последнего поиска");
            ui.horizontal_wrapped(|ui| {
                ui.group(|ui| {
                    ui.label("HID-интерфейсы");
                    ui.heading(report.checked_hid_interfaces.to_string());
                    ui.label("проверено");
                });
                ui.group(|ui| {
                    ui.label("Устройства");
                    ui.heading(report.devices.len().to_string());
                    ui.label("с реальным процентом");
                });
                ui.group(|ui| {
                    ui.label("Не подтверждены");
                    ui.heading(report.unsupported.len().to_string());
                    ui.label("не добавлены");
                });
            });

            if !report.devices.is_empty() {
                ui.add_space(8.0);
                ui.heading("Добавленные источники");
                for device in &report.devices {
                    ui.push_id(&device.id, |ui| {
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.strong(&device.label);
                                    ui.label(match device.transport {
                                        DeviceTransport::Hid => format!("USB / HID · {:04X}:{:04X}", device.vendor_id, device.product_id),
                                        DeviceTransport::BluetoothLe => "Bluetooth LE · Battery Level".to_owned(),
                                        DeviceTransport::WindowsPnp => "Windows BatteryLevel".to_owned(),
                                    });
                                    ui.label(device.battery_source.as_deref().unwrap_or("Подтверждённый источник"));
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.heading(device.battery.map(|value| format!("{value}%")).unwrap_or_else(|| "—".to_owned()));
                                });
                            });
                        });
                    });
                }
            }

            if !report.unsupported.is_empty() {
                ui.add_space(8.0);
                ui.heading("Найдено, но процент не подтверждён");
                for message in &report.unsupported {
                    ui.group(|ui| {
                        ui.label(message);
                    });
                }
            }

            if !report.errors.is_empty() {
                ui.add_space(8.0);
                ui.heading("Предупреждения");
                for error in &report.errors {
                    ui.label(error);
                }
            }
        } else {
            ui.add_space(12.0);
            ui.heading("Устройства появятся автоматически");
            ui.label("Программа не сохранит мышь или гарнитуру, пока не получит настоящее показание заряда.");
        }

        ui.add_space(16.0);
        ui.separator();
        ui.label(egui::RichText::new(&self.status)
            .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
    }


    fn show_settings(&mut self, ui: &mut egui::Ui) {
        section_intro(ui, "Настройки", "Поведение приложения и уведомления.");

        ui.group(|ui| {
            ui.heading("Запуск");
            let mut autostart = self.config.autostart;
            if ui.checkbox(&mut autostart, "Запускать приложение вместе с Windows").changed() {
                match set_autostart(autostart) {
                    Ok(()) => {
                        self.config.autostart = autostart;
                        self.save();
                        self.status = if autostart {
                            "Автозапуск включён.".into()
                        } else {
                            "Автозапуск выключен.".into()
                        };
                    }
                    Err(error) => self.status = format!("Не удалось изменить автозапуск: {error:#}"),
                }
            }
        });

        ui.add_space(10.0);
        ui.group(|ui| {
            ui.heading("Звуковые уведомления");
            if ui.checkbox(&mut self.config.sound_enabled, "Проигрывать звук при обнаружении нового устройства").changed() {
                self.save();
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Выбрать WAV-файл…").clicked() {
                    if let Some(path) = rfd::FileDialog::new().add_filter("Аудио WAV", &["wav"]).pick_file() {
                        self.config.sound_path = Some(path.to_string_lossy().to_string());
                        self.save();
                        self.status = "Пользовательский звук выбран.".into();
                    }
                }
                if ui.button("Проверить звук").clicked() {
                    play_notification_sound(self.config.sound_path.as_deref());
                }
                if ui.button("Сбросить на системный").clicked() {
                    self.config.sound_path = None;
                    self.save();
                    self.status = "Используется системный звук Windows.".into();
                }
            });
            ui.label(self.config.sound_path.as_deref().unwrap_or("Сейчас используется системный звук Windows."));
        });

        ui.add_space(10.0);
        ui.group(|ui| {
            ui.heading("Диагностика");
            ui.label("HID-отчёты открываются только для чтения. Процент не вычисляется из произвольных байтов.");
            ui.label("Журнал хранится локально; Bluetooth-адреса, серийные номера и полные HID-пути в него не записываются.");
            ui.horizontal_wrapped(|ui| {
                if ui.button("Открыть журнал").clicked() {
                    match open_log_file() {
                        Ok(()) => self.status = "Журнал открыт.".to_owned(),
                        Err(error) => self.status = format!("Не удалось открыть журнал: {error:#}"),
                    }
                }
                if ui.button("Экспортировать отчёт диагностики…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_file_name("hub-your-buttery-diagnostics.txt")
                        .save_file()
                    {
                        match fs::write(&path, diagnostics_report(&self.config)) {
                            Ok(()) => self.status = format!("Отчёт сохранён: {}", path.file_name().unwrap_or_default().to_string_lossy()),
                            Err(error) => self.status = format!("Не удалось сохранить отчёт: {error}"),
                        }
                    }
                }
            });
        });
    }
}

impl eframe::App for HubApp {
    fn ui(&mut self, ui_root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui_root.ctx().clone();

        while let Ok(update) = self.battery_rx.try_recv() {
            if let Some(device) = self.config.devices.iter_mut().find(|device| device.id == update.id) {
                let changed = device.battery != update.percent || device.connected != update.connected;
                device.battery = update.percent;
                device.connected = update.connected;
                device.battery_source = Some(update.source.clone());
                if changed {
                    let level = update.percent.map(|value| format!("{value}%")).unwrap_or_else(|| "no data".to_owned());
                    log_event("INFO", &format!("Battery state changed for {}: {level}; connected={}", device.label, update.connected));
                }
            }
        }

        while let Ok(action) = self.taskbar_actions.try_recv() {
            match action {
                taskbar_widget::TaskbarAction::OpenSettings => {
                    self.window_hidden = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                taskbar_widget::TaskbarAction::Exit => {
                    self.exiting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        if ctx.input(|input| input.viewport().close_requested()) && !self.exiting {
            self.window_hidden = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }
        if self.window_hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }

        while let Ok(message) = self.ui_rx.try_recv() {
            match message {
                UiMessage::Candidates(Ok(list)) => {
                    let previous: HashSet<String> = self.candidates.iter()
                        .map(|candidate| candidate.path.clone()).collect();
                    self.newly_detected = list.iter()
                        .filter(|candidate| !previous.contains(&candidate.path))
                        .cloned().collect();
                    self.candidates = list;
                    self.selected = 0;
                    self.last_detected_count = self.candidates.len();
                    self.last_scan_at = Some(Instant::now());
                    self.status = format!(
                        "Найдено HID-интерфейсов: {} · новых: {}.",
                        self.candidates.len(), self.newly_detected.len()
                    );
                    if !self.newly_detected.is_empty() { self.play_sound(); }
                }
                UiMessage::Candidates(Err(error)) => self.status = format!("Ошибка поиска HID: {error}"),
                UiMessage::AutoDetected(Ok(list)) => {
                    let current: HashSet<String> = list.iter()
                        .map(|candidate| candidate.path.clone()).collect();
                    let added: Vec<HidCandidate> = list.iter()
                        .filter(|candidate| !self.known_paths.contains(&candidate.path))
                        .cloned().collect();
                    let removed = self.known_paths.difference(&current).count();
                    self.candidates = list;
                    self.last_detected_count = self.candidates.len();
                    self.last_scan_at = Some(Instant::now());
                    if !added.is_empty() {
                        self.play_sound();
                        self.newly_detected = added;
                        self.status = format!(
                            "Новые HID-интерфейсы: {} · всего найдено: {}.",
                            self.newly_detected.len(), self.last_detected_count
                        );
                        self.selected = 0;
                    } else if removed > 0 {
                        self.newly_detected.clear();
                        self.status = format!(
                            "Список HID обновлён: найдено {} · исчезло {}.",
                            self.last_detected_count, removed
                        );
                    }
                    self.known_paths = current;
                    if self.selected >= self.candidates.len() { self.selected = 0; }
                }
                UiMessage::AutoDetected(Err(_)) => {}
                UiMessage::BleCandidates(Ok(list)) => {
                    self.ble_scanning = false;
                    self.ble_candidates = list;
                    self.selected_ble = 0;
                    self.status = format!("Найдено Bluetooth LE-устройств: {}.", self.ble_candidates.len());
                }
                UiMessage::BleCandidates(Err(error)) => {
                    self.ble_scanning = false;
                    self.status = format!("Bluetooth LE: {error}");
                }
                UiMessage::PnpCandidates(Ok(list)) => {
                    self.pnp_scanning = false;
                    self.pnp_candidates = list;
                    self.selected_pnp = 0;
                    self.status = format!("Найдено Windows BatteryLevel-устройств: {}.", self.pnp_candidates.len());
                }
                UiMessage::PnpCandidates(Err(error)) => {
                    self.pnp_scanning = false;
                    self.status = format!("Поиск Windows BatteryLevel завершился ошибкой: {error}");
                }
                UiMessage::AutoBatteryScan(result) => {
                    self.auto_scanning = false;
                    match result {
                        Ok(report) => self.finish_auto_battery_scan(report),
                        Err(error) => {
                            self.status = format!("Автопоиск не завершён: {error}");
                            log_event("ERROR", &format!("Automatic battery discovery failed: {error}"));
                        }
                    }
                }
                UiMessage::ChannelCheck(result) => {
                    self.channel_checking = false;
                    match result {
                        Ok((candidate, report)) => {
                            let summary = channel_check_summary(&candidate, &report);
                            self.channel_check_result = Some(summary.clone());
                            if let (Some(field), Some(percent)) = (report.battery_field.clone(), report.battery_percent) {
                                self.pending_hid = Some((candidate, field, percent));
                                self.status = format!("Получен настоящий заряд: {percent}%. Можно добавить устройство.");
                            } else {
                                self.pending_hid = None;
                                self.status = "Устройство обнаружено, но живое значение заряда не получено. Оно не будет сохранено.".to_owned();
                            }
                        }
                        Err(error) => {
                            let message = format!("Проверка канала не выполнена: {error}");
                            self.channel_check_result = Some(message.clone());
                            self.status = message;
                        }
                    }
                }
            }
        }

        if self.last_auto_scan.elapsed() >= Duration::from_secs(5) {
            self.last_auto_scan = Instant::now();
            let sender = self.ui_tx.clone();
            thread::spawn(move || {
                let result = enumerate_hid_candidates().map_err(|error| format!("{error:#}"));
                let _ = sender.send(UiMessage::AutoDetected(result));
            });
        }

        egui::Panel::top("app-header").show(ui_root, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("HB").size(20.0).strong()
                    .color(egui::Color32::from_rgb(190, 157, 241)));
                ui.vertical(|ui| {
                    ui.heading("HUB YOUR BATTERY");
                    ui.label(egui::RichText::new("Мониторинг заряда беспроводных устройств")
                        .small().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(format!("v{APP_VERSION}")).small().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                });
            });
        });

        egui::Panel::left("app-navigation").resizable(false).default_size(190.0).show(ui_root, |ui| {
            ui.add_space(8.0);
            ui.label(egui::RichText::new("РАЗДЕЛЫ").small().strong().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
            ui.separator();
            ui.selectable_value(&mut self.page, AppPage::Overview, "Обзор");
            ui.selectable_value(&mut self.page, AppPage::Devices, "Устройства");
            ui.selectable_value(&mut self.page, AppPage::Connect, "Подключение");
            ui.selectable_value(&mut self.page, AppPage::Settings, "Настройки");

            ui.add_space(20.0);
            ui.separator();
            ui.label(egui::RichText::new("СЕЙЧАС").small().strong().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
            ui.label(format!("Устройств: {}", self.config.devices.len()));
            ui.label(if self.channel_checking {
                "Проверка HID-канала…"
            } else if self.ble_scanning {
                "Поиск Bluetooth LE…"
            } else if self.pnp_scanning {
                "Поиск Windows BatteryLevel…"
            } else {
                "Ожидание"
            });
        });

        egui::Panel::bottom("app-status").show(ui_root, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&self.status).color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new("HID / Bluetooth · чтение").small()
                        .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                });
            });
        });

        egui::CentralPanel::default().show(ui_root, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                match self.page {
                    AppPage::Overview => self.show_overview(ui),
                    AppPage::Devices => self.show_devices(ui),
                    AppPage::Connect => self.show_connect(ui),
                    AppPage::Settings => self.show_settings(ui),
                }
            });
        });

        if let Ok(mut snapshot) = self.taskbar_snapshot.lock() {
            *snapshot = self.config.devices.iter().map(|device| taskbar_widget::TaskbarEntry {
                kind: match device.kind {
                    DeviceKind::Mouse => 0,
                    DeviceKind::Headset => 1,
                    DeviceKind::Other => 2,
                },
                percent: device.battery,
            }).collect();
        }
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

#[cfg(windows)]
struct SingleInstanceGuard(*mut std::ffi::c_void);

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe { let _ = CloseHandle(self.0); }
    }
}

#[cfg(windows)]
fn acquire_single_instance() -> anyhow::Result<Option<SingleInstanceGuard>> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(attributes: *mut c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
        fn GetLastError() -> u32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn FindWindowW(class_name: *const u16, window_name: *const u16) -> *mut c_void;
        fn ShowWindow(hwnd: *mut c_void, command: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    }

    let mutex_name: Vec<u16> = "Local\\Takusima.HubYourButtery.SingleInstance".encode_utf16().chain(Some(0)).collect();
    let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 1, mutex_name.as_ptr()) };
    if handle.is_null() {
        return Err(anyhow!("Windows не смог создать mutex единственного экземпляра"));
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let title: Vec<u16> = APP_NAME.encode_utf16().chain(Some(0)).collect();
            for _ in 0..10 {
                let window = FindWindowW(std::ptr::null(), title.as_ptr());
                if !window.is_null() {
                    let _ = ShowWindow(window, 9);
                    let _ = SetForegroundWindow(window);
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(SingleInstanceGuard(handle)))
}

#[cfg(not(windows))]
struct SingleInstanceGuard;

#[cfg(not(windows))]
fn acquire_single_instance() -> anyhow::Result<Option<SingleInstanceGuard>> {
    Ok(Some(SingleInstanceGuard))
}

fn main() -> eframe::Result<()> {
    let _instance_guard = match acquire_single_instance() {
        Ok(Some(guard)) => guard,
        Ok(None) => return Ok(()),
        Err(error) => {
            eprintln!("Single-instance check failed: {error:#}");
            return Err(eframe::Error::AppCreation(Box::new(std::io::Error::other(format!("{error:#}")))));
        }
    };

    log_event("INFO", &format!("Application started: {APP_VERSION}"));
    let path = config_path().map_err(|error| {
        eframe::Error::AppCreation(Box::new(std::io::Error::other(format!("{error:#}"))))
    })?;
    let config = load_config(&path).unwrap_or_else(|error| {
        log_event("ERROR", &format!("Configuration load failed: {error:#}"));
        AppConfig::default()
    });
    if config.autostart { let _ = set_autostart(true); }
    let (tx, rx) = mpsc::channel();
    let (taskbar_snapshot, taskbar_actions) = taskbar_widget::launch();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([980.0, 740.0])
            .with_min_inner_size([760.0, 600.0])
            .with_title(APP_NAME),
        ..Default::default()
    };
    eframe::run_native(APP_NAME, options, Box::new(move |cc| {
        apply_ui_theme(&cc.egui_ctx);
        Ok(Box::new(HubApp::new(config, path, rx, tx, taskbar_snapshot, taskbar_actions)))
    }))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_mouse_hid_collections_visible() {
        assert!(!is_standard_keyboard(0x01, 0x02));
        assert!(is_standard_keyboard(0x01, 0x06));
        assert!(is_standard_keyboard(0x07, 0x06));
        assert!(!is_standard_keyboard(0xFF00, 0x01));
    }

    #[test]
    fn detects_standard_battery_strength_usage_only() {
        // Usage Page 0x06, Usage 0x20, logical range 0..100, 8-bit variable Input.
        let descriptor = [
            0x05, 0x06, 0x09, 0x20, 0x15, 0x00, 0x25, 0x64,
            0x75, 0x08, 0x95, 0x01, 0x81, 0x02,
        ];
        let layout = parse_report_descriptor(&descriptor);
        assert_eq!(layout.battery_fields.len(), 1);
        assert_eq!(layout.battery_fields[0].logical_maximum, 100);
        assert_eq!(layout.battery_fields[0].report_length, 1);
    }

    #[test]
    fn does_not_treat_arbitrary_hid_bytes_as_battery() {
        // The same numeric field on an unrelated usage page is not a battery field.
        let descriptor = [
            0x05, 0x01, 0x09, 0x02, 0x15, 0x00, 0x25, 0x64,
            0x75, 0x08, 0x95, 0x01, 0x81, 0x02,
        ];
        assert!(parse_report_descriptor(&descriptor).battery_fields.is_empty());
    }

    #[test]
    fn decodes_only_descriptor_defined_battery_payload() {
        let field = HidBatteryField {
            kind: ReportKind::Input,
            report_id: None,
            report_length: 1,
            bit_offset: 0,
            bit_size: 8,
            logical_minimum: 0,
            logical_maximum: 100,
        };
        assert_eq!(decode_battery_payload(&field, &[73]), Some(73));
        assert_eq!(decode_battery_payload(&field, &[101]), None);
        assert_eq!(decode_battery_payload(&field, &[]), None);
    }
}
