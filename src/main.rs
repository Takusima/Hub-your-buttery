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
    #[serde(default)]
    battery_source: Option<String>,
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
struct HidStatusCheck {
    byte_offset: usize,
    allowed_values: Vec<u8>,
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
    #[serde(default)]
    signature: Option<Vec<u8>>,
    #[serde(default)]
    status_check: Option<HidStatusCheck>,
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
    AutoBatteryScan(Result<AutoBatteryScanReport, String>),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppPage { Overview, Devices, Connect, Settings }

#[derive(Debug, Clone, Default)]
struct AutoBatteryScanReport {
    checked_hid_interfaces: usize,
    devices: Vec<SavedDevice>,
    unsupported: Vec<String>,
    errors: Vec<String>,
}

#[derive(Debug, Default)]
struct HidProbeResult {
    input_report_count: usize,
    feature_report_count: usize,
    input_frames: usize,
    feature_reads: usize,
    input_samples: Vec<String>,
    feature_samples: Vec<String>,
    battery_percent: Option<u8>,
    battery_field: Option<HidBatteryField>,
}

const BATTERY_LEVEL_UUID: uuid::Uuid = uuid::Uuid::from_u128(0x0000_2A19_0000_1000_8000_0080_5F9B_34FB);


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

fn is_bluetooth_accessory_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["mouse", "mice", "head", "buds", "ear", "keyboard", "gamepad", "controller",
     "speaker", "audio", "airpods", "zone", "z51", "dexp", "gs-crush", "dgs-crush"]
        .iter()
        .any(|token| name.contains(token))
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

                let properties = peripheral.properties().await.ok().flatten();
                let name = properties.as_ref().and_then(|value| value.local_name.clone())
                    .unwrap_or_else(|| "Bluetooth LE устройство".to_owned());
                if !is_bluetooth_accessory_name(&name) {
                    continue;
                }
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
    let dexp_protocol = field.status_check.is_some();
    let source = if dexp_protocol {
        "DEXP GS Crush · vendor HID report 0x4811"
    } else if field.signature.is_some() {
        "Xenta-compatible battery frame · 03 55 40 01"
    } else {
        "HID Battery Strength"
    };
    let name = if dexp_protocol { "DEXP GS Crush".to_owned() } else { name };
    let kind = if dexp_protocol || field.signature.is_some() { DeviceKind::Mouse } else { guess_device_kind(&name) };
    SavedDevice {
        id,
        label: name.clone(),
        kind,
        path: candidate.path,
        vendor_id: candidate.vendor_id,
        product_id: candidate.product_id,
        transport: DeviceTransport::Hid,
        battery_field: Some(field),
        battery: Some(percent),
        connected: true,
        battery_source: Some(source.to_owned()),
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
            let result = probe_hid_candidate(&candidate, Duration::from_secs(3))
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
            Ok(probe) if probe.battery_percent.is_some() && probe.battery_field.is_some() => {
                report.devices.push(make_hid_saved_device(
                    candidate,
                    probe.battery_field.expect("checked above"),
                    probe.battery_percent.expect("checked above"),
                ));
            }
            Ok(probe) => {
                if is_dexp_gs_crush(&candidate) || candidate.vendor_id == 0x1D57 {
                    let display_name = if is_dexp_gs_crush(&candidate) {
                        "DEXP GS Crush"
                    } else {
                        "Xenta / 1D57 HID interface"
                    };
                    let mode = if is_dexp_gs_crush(&candidate) {
                        dexp_connection_label(&candidate)
                    } else {
                        "режим не определён"
                    };
                    report.unsupported.push(format!(
                        "{display_name} · {:04X}:{:04X} · {} · интерфейс {} · Usage {:04X}:{:04X}: Input Reports {} / входящих {}, Feature Reports {} / успешных чтений {}. Input samples: {:?}. Feature samples: {:?}. Формат батареи не подтверждён, устройство не добавлено.",
                        candidate.vendor_id,
                        candidate.product_id,
                        mode,
                        candidate.interface_number,
                        candidate.usage_page,
                        candidate.usage,
                        probe.input_report_count,
                        probe.input_frames,
                        probe.feature_report_count,
                        probe.feature_reads,
                        probe.input_samples,
                        probe.feature_samples,
                    ));
                    log_event("INFO", &format!(
                        "{display_name} {:04X}:{:04X} interface {} HID sample; input={:?}; feature={:?}",
                        candidate.vendor_id,
                        candidate.product_id,
                        candidate.interface_number,
                        probe.input_samples,
                        probe.feature_samples,
                    ));
                }
            }
            Err(error) => {
                if is_dexp_gs_crush(&candidate) || candidate.vendor_id == 0x1D57 {
                    report.unsupported.push(format!(
                        "1D57 / DEXP HID interface {:04X}:{:04X} · интерфейс {} · Usage {:04X}:{:04X}: {error}",
                        candidate.vendor_id,
                        candidate.product_id,
                        candidate.interface_number,
                        candidate.usage_page,
                        candidate.usage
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

fn diagnostics_report(config: &AppConfig, auto_scan: Option<&AutoBatteryScanReport>) -> String {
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
    if let Some(scan) = auto_scan {
        let _ = writeln!(report, "\nLast automatic scan:");
        let _ = writeln!(report, "HID interfaces checked: {}", scan.checked_hid_interfaces);
        let _ = writeln!(report, "Battery-backed devices found: {}", scan.devices.len());
        for item in &scan.unsupported {
            let _ = writeln!(report, "Unsupported device: {item}");
        }
        for item in &scan.errors {
            let _ = writeln!(report, "Scan warning: {item}");
        }
    }
    report.push_str("Privacy: instance paths, Bluetooth addresses, serial numbers and raw HID paths are omitted. HID sample bytes are included only for DEXP GS Crush diagnostic records.\n");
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
                                signature: None,
                                status_check: None,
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
    if let Some(check) = &field.status_check {
        let status = *payload.get(check.byte_offset)?;
        if !check.allowed_values.contains(&status) {
            return None;
        }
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
    if let Some(signature) = &field.signature {
        if !payload.starts_with(signature) {
            return None;
        }
    }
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

fn decode_xenta_battery_frame(report: &[u8]) -> Option<u8> {
    if report.len() < 5
        || report[..4] != [0x03, 0x55, 0x40, 0x01]
        || report[4] > 100
    {
        return None;
    }
    Some(report[4])
}

fn xenta_battery_field() -> HidBatteryField {
    HidBatteryField {
        kind: ReportKind::Input,
        report_id: Some(0x03),
        report_length: 4,
        bit_offset: 24,
        bit_size: 8,
        logical_minimum: 0,
        logical_maximum: 100,
        signature: Some(vec![0x55, 0x40, 0x01]),
        status_check: None,
    }
}

fn is_dexp_gs_crush_receiver(candidate: &HidCandidate) -> bool {
    candidate.vendor_id == 0x1D57
        && candidate.product_id == 0xA001
        && candidate.usage_page == 0xFF01
        && candidate.usage == 0x0001
}

fn dexp_gs_crush_battery_field() -> HidBatteryField {
    HidBatteryField {
        kind: ReportKind::Input,
        report_id: Some(0x11),
        report_length: 4,
        bit_offset: 24,
        bit_size: 8,
        logical_minimum: 0,
        logical_maximum: 100,
        signature: Some(vec![0x11, 0x48]),
        // The vendor report carries a state byte before the percentage.
        // The official utility handles states 2 and 3 as battery states.
        status_check: Some(HidStatusCheck {
            byte_offset: 2,
            allowed_values: vec![0x02, 0x03],
        }),
    }
}

fn decode_dexp_gs_crush_battery_report(
    candidate: &HidCandidate,
    layout: &ReportLayout,
    report: &[u8],
) -> Option<(HidBatteryField, u8)> {
    if !is_dexp_gs_crush_receiver(candidate)
        || !layout.has_report_ids
        || !layout.input_reports.iter().any(|item| item.report_id == Some(0x11))
    {
        return None;
    }

    let field = dexp_gs_crush_battery_field();
    decode_hid_battery_report(&field, true, report).map(|percent| (field, percent))
}

fn format_hid_sample(bytes: &[u8]) -> String {
    bytes.iter().take(24).map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(" ")
}

fn probe_hid_candidate(
    candidate: &HidCandidate,
    timeout: Duration,
) -> Result<HidProbeResult> {
    let api = HidApi::new().context("Не удалось инициализировать HIDAPI")?;
    let path = CString::new(candidate.path.as_bytes()).context("Некорректный HID path")?;
    let device = api.open_path(&path).context("Не удалось открыть HID-интерфейс")?;
    let layout = read_report_layout(&device);

    let mut result = HidProbeResult {
        input_report_count: layout.input_reports.len(),
        feature_report_count: layout.feature_reports.len(),
        ..Default::default()
    };

    let started = Instant::now();
    let mut next_feature_read = Instant::now();
    let mut input_available = !layout.input_reports.is_empty();
    let mut last_xenta_percent = None;
    let mut xenta_matching_frames = 0u8;
    let mut buffer = [0u8; REPORT_BUFFER_SIZE];

    while started.elapsed() < timeout {
        if input_available {
            match device.read_timeout(&mut buffer, 100) {
                Ok(length) if length > 0 => {
                    result.input_frames += 1;
                    if candidate.vendor_id == 0x1D57 && result.input_samples.len() < 6 {
                        result.input_samples.push(format_hid_sample(&buffer[..length]));
                    }

                    // Recognize the complete PAW3311/Xenta wireless battery frame,
                    // and require three repeated valid readings before accepting it.
                    if result.battery_percent.is_none() && candidate.vendor_id == 0x1D57 {
                        if let Some(percent) = decode_xenta_battery_frame(&buffer[..length]) {
                            if last_xenta_percent == Some(percent) {
                                xenta_matching_frames = xenta_matching_frames.saturating_add(1);
                            } else {
                                last_xenta_percent = Some(percent);
                                xenta_matching_frames = 1;
                            }
                            if xenta_matching_frames >= 3 {
                                result.battery_field = Some(xenta_battery_field());
                                result.battery_percent = Some(percent);
                            }
                        }
                    }

                    if result.battery_percent.is_none() {
                        if let Some((field, percent)) = decode_dexp_gs_crush_battery_report(
                            candidate,
                            &layout,
                            &buffer[..length],
                        ) {
                            result.battery_field = Some(field);
                            result.battery_percent = Some(percent);
                        }
                    }

                    if result.battery_percent.is_none() {
                        if let Some((field, percent)) = decode_battery_report_fields(
                            &layout,
                            ReportKind::Input,
                            &buffer[..length],
                        ) {
                            result.battery_field = Some(field);
                            result.battery_percent = Some(percent);
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => input_available = false,
            }
        }

        // Even when no standard Battery Strength field is declared, inspect
        // read-only Feature Reports so diagnostics can show whether a vendor
        // interface responds. Their bytes are not interpreted as percentages.
        if Instant::now() >= next_feature_read {
            for definition in &layout.feature_reports {
                let mut feature = vec![0u8; definition.payload_length + 1];
                feature[0] = definition.report_id.unwrap_or(0);
                if let Ok(length) = device.get_feature_report(&mut feature) {
                    if length > 0 {
                        result.feature_reads += 1;
                        if candidate.vendor_id == 0x1D57 && result.feature_samples.len() < 6 {
                            result.feature_samples.push(format_hid_sample(&feature[..length]));
                        }
                        if result.battery_percent.is_none() {
                            if let Some((field, percent)) = decode_battery_report_fields(
                                &layout,
                                ReportKind::Feature,
                                &feature[..length],
                            ) {
                                result.battery_field = Some(field);
                                result.battery_percent = Some(percent);
                            }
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

    Ok(result)
}

fn is_dexp_gs_crush(candidate: &HidCandidate) -> bool {
    let product = candidate.product_name.to_ascii_lowercase();
    let manufacturer = candidate.manufacturer.to_ascii_lowercase();
    (candidate.vendor_id == 0x1D57 && matches!(candidate.product_id, 0xA001 | 0xA011))
        || product.contains("dgs-crush")
        || product.contains("dgs crush")
        || (manufacturer.contains("dexp") && product.contains("crush"))
}

fn dexp_connection_label(candidate: &HidCandidate) -> &'static str {
    match (candidate.vendor_id, candidate.product_id) {
        (0x1D57, 0xA001) => "Ресивер 2,4 ГГц",
        (0x1D57, 0xA011) => "USB Type-C",
        _ => "Режим подключения не определён",
    }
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
                        decode_hid_battery_report(field, field.report_id.is_some(), &buffer[..length])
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
                    source: profile.battery_source.clone().unwrap_or_else(|| {
                        "USB / 2,4 ГГц HID · подтверждённое поле батареи".to_owned()
                    }),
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
    pending_remove: Option<String>,
    auto_scanning: bool,
    auto_scan_report: Option<AutoBatteryScanReport>,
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
        let mut app = Self {
            config,
            path,
            page: AppPage::Overview,
            pending_remove: None,
            auto_scanning: false,
            auto_scan_report: None,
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

    fn start_auto_battery_scan(&mut self) {
        if self.auto_scanning {
            return;
        }
        self.auto_scanning = true;
        self.auto_scan_report = None;
        self.status = "Автоматически проверяю все HID-, Bluetooth- и Windows-источники батареи…".to_owned();
        let sender = self.ui_tx.clone();
        thread::spawn(move || {
            let result = automatic_battery_scan().map_err(|error| format!("{error:#}"));
            let _ = sender.send(UiMessage::AutoBatteryScan(result));
        });
    }

    fn finish_auto_battery_scan(&mut self, report: AutoBatteryScanReport) {
        let mut added = 0usize;
        let mut duplicates = 0usize;

        for device in report.devices.iter().cloned() {
            // A profile is eligible only when discovery has a live device-reported percentage.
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
        } else if duplicates > 0 {
            format!("Автопоиск завершён: найдены только уже сохранённые устройства ({duplicates}).")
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
}

fn apply_ui_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.window_fill = egui::Color32::from_rgb(18, 17, 27);
    style.visuals.panel_fill = egui::Color32::from_rgb(22, 21, 33);
    style.visuals.extreme_bg_color = egui::Color32::from_rgb(14, 13, 21);
    style.visuals.faint_bg_color = egui::Color32::from_rgb(29, 27, 41);
    style.visuals.code_bg_color = egui::Color32::from_rgb(16, 15, 24);
    style.visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(30, 28, 43);
    style.visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(41, 38, 57);
    style.visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(58, 48, 80);
    style.visuals.widgets.active.bg_fill = egui::Color32::from_rgb(79, 58, 112);
    style.visuals.selection.bg_fill = egui::Color32::from_rgb(94, 68, 133);
    style.visuals.selection.stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(194, 167, 239));
    style.visuals.override_text_color = Some(egui::Color32::from_rgb(238, 235, 246));
    style.spacing.item_spacing = egui::vec2(12.0, 11.0);
    style.spacing.button_padding = egui::vec2(15.0, 9.0);
    style.spacing.indent = 18.0;
    style.animation_time = 0.16;
    style.text_styles.insert(
        egui::TextStyle::Heading,
        egui::FontId::new(23.0, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::new(15.0, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::new(14.5, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::new(12.0, egui::FontFamily::Proportional),
    );
    ctx.set_style_of(egui::Theme::Dark, style);
}

fn primary_action(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let selection = ui.visuals().selection;
    let button = egui::Button::new(
        egui::RichText::new(label).color(selection.stroke.color).strong(),
    )
    .fill(selection.bg_fill);
    ui.add_enabled(enabled, button)
}

fn section_intro(ui: &mut egui::Ui, title: &str, description: &str) {
    ui.add_space(4.0);
    ui.heading(title);
    ui.label(
        egui::RichText::new(description)
            .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())),
    );
    ui.add_space(12.0);
}

fn device_kind_label(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Mouse => "Мышь",
        DeviceKind::Headset => "Гарнитура",
        DeviceKind::Other => "Устройство",
    }
}

fn transport_label(transport: DeviceTransport) -> &'static str {
    match transport {
        DeviceTransport::Hid => "USB / 2,4 ГГц",
        DeviceTransport::BluetoothLe => "Bluetooth LE",
        DeviceTransport::WindowsPnp => "Windows Battery API",
    }
}

fn battery_state_label(percent: Option<u8>, connected: bool) -> &'static str {
    match (percent, connected) {
        (Some(_), true) => "Заряд получен · мониторинг активен",
        (Some(_), false) => "Последнее показание · устройство отключено",
        (None, true) => "Подключено · заряд пока не предоставлен",
        (None, false) => "Нет соединения или данных",
    }
}

fn show_battery_value(ui: &mut egui::Ui, percent: Option<u8>) {
    match percent {
        Some(value) => {
            let color = if value <= 20 {
                ui.visuals().warn_fg_color
            } else {
                ui.visuals().selection.stroke.color
            };
            ui.label(egui::RichText::new(format!("{value}%")).size(28.0).strong().color(color));
            ui.add(
                egui::ProgressBar::new(value as f32 / 100.0)
                    .desired_width(142.0)
                    .desired_height(9.0)
                    .show_percentage(),
            );
        }
        None => {
            ui.label(egui::RichText::new("—").size(28.0).strong()
                .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
            ui.label("Нет показания");
        }
    }
}

impl HubApp {
    fn show_overview(&mut self, ui: &mut egui::Ui) {
        section_intro(ui, "Обзор", "Уровень заряда и состояние подключённых устройств.");

        let device_count = self.config.devices.len();
        let reading_count = self.config.devices.iter().filter(|device| device.battery.is_some()).count();
        let connected_count = self.config.devices.iter().filter(|device| device.connected).count();

        ui.horizontal_wrapped(|ui| {
            for (label, value, hint) in [
                ("УСТРОЙСТВА", device_count.to_string(), "в списке"),
                ("С ЗАРЯДОМ", reading_count.to_string(), "получают показания"),
                ("ПОДКЛЮЧЕНО", connected_count.to_string(), "сейчас"),
            ] {
                ui.group(|ui| {
                    ui.set_min_width(138.0);
                    ui.label(egui::RichText::new(label).small().strong()
                        .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                    ui.label(egui::RichText::new(value).size(27.0).strong());
                    ui.label(egui::RichText::new(hint).small()
                        .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                });
            }
        });

        ui.add_space(6.0);
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("МОНИТОРИНГ БАТАРЕИ").small().strong()
                        .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                    ui.heading(if self.auto_scanning { "Идёт поиск устройств" } else if device_count > 0 {
                        "Мониторинг готов"
                    } else {
                        "Подключи первое устройство"
                    });
                    ui.label(if self.auto_scanning {
                        "Проверяю доступные интерфейсы и ищу подтверждённые показатели заряда."
                    } else if device_count > 0 {
                        "Сохранённые устройства проверяются автоматически в фоновом режиме."
                    } else {
                        "Автоматически найду мыши и гарнитуры, которые сообщают реальный процент."
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.auto_scanning {
                        ui.spinner();
                    }
                    if primary_action(
                        ui,
                        if device_count == 0 { "Найти устройства" } else { "Добавить устройство" },
                        !self.auto_scanning,
                    ).clicked() {
                        self.page = AppPage::Connect;
                        self.start_auto_battery_scan();
                    }
                });
            });
        });

        if self.config.devices.is_empty() {
            ui.add_space(8.0);
            ui.group(|ui| {
                ui.strong("Пока нет сохранённых устройств");
                ui.label("Заряд не будет придуман: устройство появится здесь только после успешного чтения процента из его протокола.");
                ui.label("Для DEXP GS Crush подключи комплектный ресивер 2,4 ГГц.");
            });
        } else {
            ui.add_space(8.0);
            ui.heading("Ваши устройства");
            let devices = self.config.devices.clone();
            for device in devices {
                ui.push_id(&device.id, |ui| {
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.strong(&device.label);
                                ui.label(format!("{} · {}", device_kind_label(device.kind), transport_label(device.transport)));
                                ui.label(battery_state_label(device.battery, device.connected));
                                ui.label(egui::RichText::new(device.battery_source.as_deref().unwrap_or("Источник ещё не определён"))
                                    .small().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                show_battery_value(ui, device.battery);
                            });
                        });
                    });
                });
            }
        }
    }

    fn show_devices(&mut self, ui: &mut egui::Ui) {
        section_intro(ui, "Устройства", "Сохранённые профили, источник процента и состояние соединения.");

        if self.config.devices.is_empty() {
            ui.group(|ui| {
                ui.heading("Список пуст");
                ui.label("Добавь устройство через автоматическую проверку. Пустые профили не создаются.");
                if primary_action(ui, "Найти устройства", true).clicked() {
                    self.page = AppPage::Connect;
                    self.start_auto_battery_scan();
                }
            });
        } else {
            let devices = self.config.devices.clone();
            for device in devices {
                ui.push_id(&device.id, |ui| {
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.heading(&device.label);
                                ui.label(format!("{} · {}", device_kind_label(device.kind), transport_label(device.transport)));
                                ui.label(battery_state_label(device.battery, device.connected));
                                if device.transport == DeviceTransport::Hid {
                                    ui.label(format!("VID {:04X} · PID {:04X}", device.vendor_id, device.product_id));
                                }
                                ui.label(egui::RichText::new(device.battery_source.as_deref().unwrap_or("Источник не определён"))
                                    .small().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                show_battery_value(ui, device.battery);
                            });
                        });
                        ui.separator();
                        if ui.button("Удалить из списка").clicked() {
                            self.pending_remove = Some(device.id.clone());
                        }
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
                    ui.label("Мониторинг этого профиля будет остановлен после удаления.");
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
            "Подключение",
            "Автоматически ищем устройства и принимаем только проверенный процент 0–100.",
        );

        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("АВТОМАТИЧЕСКИЙ МАСТЕР").small().strong()
                        .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                    ui.heading(if self.auto_scanning { "Проверка устройств…" } else { "Найти заряд устройств" });
                    ui.label("Проверяются HID, Bluetooth LE и свойства батареи Windows.");
                    ui.label("Пошевели мышью во время поиска, чтобы ресивер передал входящие отчёты.");
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.auto_scanning {
                        ui.spinner();
                    }
                    if primary_action(ui, "Начать поиск", !self.auto_scanning).clicked() {
                        self.start_auto_battery_scan();
                    }
                });
            });
            if self.auto_scanning {
                ui.add_space(4.0);
                ui.add(egui::ProgressBar::new(0.55).animate(true).desired_width(ui.available_width()));
                ui.label("Идёт чтение интерфейсов. Это может занять несколько секунд.");
            }
        });

        ui.add_space(8.0);
        ui.group(|ui| {
            ui.heading("DEXP GS Crush");
            ui.label("Для чтения уровня заряда используй комплектный ресивер 2,4 ГГц.");
            ui.label("Официальная утилита ищет VID:PID 1D57:A001 и HID Usage Page / Usage FF01:01.");
            ui.label("При подключении только по USB Type-C (1D57:A011) фирменный батарейный отчёт не ожидается.");
        });

        if let Some(report) = &self.auto_scan_report {
            ui.add_space(8.0);
            ui.heading("Результат проверки");
            ui.horizontal_wrapped(|ui| {
                for (title, value, caption) in [
                    ("HID", report.checked_hid_interfaces.to_string(), "интерфейсов проверено"),
                    ("ЗАРЯД", report.devices.len().to_string(), "подтверждённых источников"),
                    ("НЕТ ДАННЫХ", report.unsupported.len().to_string(), "найдено без процента"),
                ] {
                    ui.group(|ui| {
                        ui.set_min_width(120.0);
                        ui.label(egui::RichText::new(title).small().strong()
                            .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                        ui.label(egui::RichText::new(value).size(24.0).strong());
                        ui.label(egui::RichText::new(caption).small());
                    });
                }
            });

            if !report.devices.is_empty() {
                ui.add_space(6.0);
                ui.heading("Устройства с подтверждённым зарядом");
                for device in &report.devices {
                    ui.push_id(&device.id, |ui| {
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.strong(&device.label);
                                    ui.label(device.battery_source.as_deref().unwrap_or("Подтверждённый источник"));
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    show_battery_value(ui, device.battery);
                                });
                            });
                        });
                    });
                }
            }
            if !report.unsupported.is_empty() {
                ui.add_space(6.0);
                egui::CollapsingHeader::new(format!("Найдено без подтверждённого процента ({})", report.unsupported.len()))
                    .default_open(true)
                    .show(ui, |ui| {
                        for message in &report.unsupported {
                            ui.group(|ui| { ui.label(message); });
                        }
                    });
            }
            if !report.errors.is_empty() {
                egui::CollapsingHeader::new(format!("Предупреждения ({})", report.errors.len()))
                    .show(ui, |ui| {
                        for error in &report.errors {
                            ui.label(egui::RichText::new(error).color(ui.visuals().warn_fg_color));
                        }
                    });
            }
        } else {
            ui.add_space(8.0);
            ui.label("Результат последней проверки появится здесь. Если процент не найден, устройство не попадёт в список мониторинга.");
        }
    }

    fn show_settings(&mut self, ui: &mut egui::Ui) {
        section_intro(ui, "Настройки", "Запуск, уведомления и обслуживание приложения.");

        ui.group(|ui| {
            ui.heading("Запуск Windows");
            let mut autostart = self.config.autostart;
            if ui.checkbox(&mut autostart, "Запускать приложение вместе с Windows").changed() {
                match set_autostart(autostart) {
                    Ok(()) => {
                        self.config.autostart = autostart;
                        self.save();
                        self.status = if autostart { "Автозапуск включён.".into() } else { "Автозапуск выключен.".into() };
                    }
                    Err(error) => {
                        self.status = format!("Не удалось изменить автозапуск: {error:#}");
                    }
                }
            }
        });

        ui.add_space(8.0);
        ui.group(|ui| {
            ui.heading("Уведомления");
            if ui.checkbox(&mut self.config.sound_enabled, "Звук при обнаружении устройства").changed() {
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
                if ui.button("Системный звук").clicked() {
                    self.config.sound_path = None;
                    self.save();
                    self.status = "Используется системный звук Windows.".into();
                }
            });
            ui.label(self.config.sound_path.as_deref().unwrap_or("Используется системный звук Windows."));
        });

        ui.add_space(8.0);
        ui.group(|ui| {
            ui.heading("Журнал и диагностика");
            ui.label("Отчёт не содержит серийных номеров, Bluetooth-адресов или полных HID-путей.");
            ui.horizontal_wrapped(|ui| {
                if ui.button("Открыть журнал").clicked() {
                    match open_log_file() {
                        Ok(()) => self.status = "Журнал открыт.".to_owned(),
                        Err(error) => self.status = format!("Не удалось открыть журнал: {error:#}"),
                    }
                }
                if ui.button("Экспортировать отчёт…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_file_name("hub-your-buttery-diagnostics.txt")
                        .save_file()
                    {
                        match fs::write(&path, diagnostics_report(&self.config, self.auto_scan_report.as_ref())) {
                            Ok(()) => self.status = format!("Отчёт сохранён: {}", path.file_name().unwrap_or_default().to_string_lossy()),
                            Err(error) => self.status = format!("Не удалось сохранить отчёт: {error}"),
                        }
                    }
                }
            });
        });
    }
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
                    ui.label("Автопоиск проверит доступные источники и добавит устройство только после получения процента заряда.");
                    ui.label("Поддержка зависит от протокола конкретной модели.");
                });
                if primary_action(ui, "Найти устройства с зарядом", true).clicked() {
                    self.page = AppPage::Connect;
                    self.start_auto_battery_scan();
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
                ui.label("Ни одно устройство с подтверждённым зарядом ещё не добавлено.");
                if primary_action(ui, "Найти устройства с зарядом", true).clicked() {
                    self.page = AppPage::Connect;
                    self.start_auto_battery_scan();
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
                    ui.label("Во время поиска пошевели мышью 2–3 секунды, чтобы получить входящие USB/HID-отчёты.");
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
                        match fs::write(&path, diagnostics_report(&self.config, self.auto_scan_report.as_ref())) {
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
                    let level = update.percent.map(|value| format!("{value}%")).unwrap_or_else(|| "нет данных".to_owned());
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

        while let Ok(UiMessage::AutoBatteryScan(result)) = self.ui_rx.try_recv() {
            self.auto_scanning = false;
            match result {
                Ok(report) => self.finish_auto_battery_scan(report),
                Err(error) => {
                    self.status = format!("Автопоиск не завершён: {error}");
                    log_event("ERROR", &format!("Automatic battery discovery failed: {error}"));
                }
            }
        }

        egui::Panel::top("app-header").show(ui_root, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("HB")
                        .size(22.0)
                        .strong()
                        .color(ui.visuals().selection.stroke.color),
                );
                ui.vertical(|ui| {
                    ui.heading("HUB YOUR BATTERY");
                    ui.label(
                        egui::RichText::new("Мониторинг заряда беспроводных устройств")
                            .small()
                            .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(format!("v{APP_VERSION}")).small()
                        .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                    ui.label(if self.auto_scanning { "● Выполняется поиск" } else { "● Мониторинг" });
                });
            });
        });

        egui::Panel::left("app-navigation")
            .resizable(false)
            .default_size(210.0)
            .show(ui_root, |ui| {
                ui.set_min_width(190.0);
                ui.add_space(10.0);
                ui.label(egui::RichText::new("РАЗДЕЛЫ").small().strong()
                    .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                ui.separator();
                ui.add_space(4.0);
                ui.selectable_value(&mut self.page, AppPage::Overview, "◈  Обзор");
                ui.selectable_value(&mut self.page, AppPage::Devices, "▣  Устройства");
                ui.selectable_value(&mut self.page, AppPage::Connect, "⌁  Подключение");
                ui.selectable_value(&mut self.page, AppPage::Settings, "⚙  Настройки");

                ui.add_space(20.0);
                ui.separator();
                ui.label(egui::RichText::new("СЕЙЧАС").small().strong()
                    .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                ui.label(format!("В списке: {}", self.config.devices.len()));
                ui.label(format!("С показанием: {}", self.config.devices.iter().filter(|device| device.battery.is_some()).count()));
                ui.label(if self.auto_scanning { "Идёт автоматическая проверка" } else { "Фоновый мониторинг" });
            });

        egui::Panel::bottom("app-status").show(ui_root, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&self.status)
                    .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new("Процент только из подтверждённого источника")
                        .small()
                        .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                });
            });
        });

        egui::CentralPanel::default().show(ui_root, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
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
    fn dexp_receiver_is_restricted_to_the_official_hid_collection() {
        let candidate = HidCandidate {
            path: "hid#receiver".to_owned(),
            product_name: "2.4G Receiver".to_owned(),
            manufacturer: "Unknown".to_owned(),
            vendor_id: 0x1D57,
            product_id: 0xA001,
            interface_number: 1,
            usage_page: 0xFF01,
            usage: 0x0001,
        };
        let wrong_usage = HidCandidate { usage: 0x0002, ..candidate.clone() };
        let wrong_pid = HidCandidate { product_id: 0xA011, ..candidate.clone() };
        assert!(is_dexp_gs_crush_receiver(&candidate));
        assert!(!is_dexp_gs_crush_receiver(&wrong_usage));
        assert!(!is_dexp_gs_crush_receiver(&wrong_pid));
    }

    #[test]
    fn dexp_battery_frame_requires_report_header_state_and_valid_percent() {
        let candidate = HidCandidate {
            path: "hid#receiver".to_owned(),
            product_name: "2.4G Receiver".to_owned(),
            manufacturer: "Unknown".to_owned(),
            vendor_id: 0x1D57,
            product_id: 0xA001,
            interface_number: 1,
            usage_page: 0xFF01,
            usage: 0x0001,
        };
        let layout = ReportLayout {
            has_report_ids: true,
            input_reports: vec![ReportDefinition { report_id: Some(0x11), payload_length: 4 }],
            ..Default::default()
        };
        assert_eq!(
            decode_dexp_gs_crush_battery_report(&candidate, &layout, &[0x11, 0x11, 0x48, 0x02, 73])
                .map(|(_, value)| value),
            Some(73)
        );
        assert_eq!(
            decode_dexp_gs_crush_battery_report(&candidate, &layout, &[0x11, 0x11, 0x48, 0x03, 0])
                .map(|(_, value)| value),
            Some(0)
        );
        assert_eq!(decode_dexp_gs_crush_battery_report(
            &candidate, &layout, &[0x11, 0x11, 0x48, 0x01, 73]), None);
        assert_eq!(decode_dexp_gs_crush_battery_report(
            &candidate, &layout, &[0x11, 0x11, 0x49, 0x02, 73]), None);
        assert_eq!(decode_dexp_gs_crush_battery_report(
            &candidate, &layout, &[0x11, 0x11, 0x48, 0x02, 101]), None);
    }

    #[test]
    fn xenta_battery_parser_requires_the_entire_known_frame() {
        assert_eq!(decode_xenta_battery_frame(&[0x03, 0x55, 0x40, 0x01, 0x50]), Some(80));
        assert_eq!(decode_xenta_battery_frame(&[0x03, 0x55, 0x40, 0x02, 0x50]), None);
        assert_eq!(decode_xenta_battery_frame(&[0x03, 0x55, 0x40, 0x01, 0x65]), None);
        assert_eq!(decode_xenta_battery_frame(&[0x03, 0x55, 0x40, 0x01]), None);
    }

    #[test]
    fn xenta_profile_rechecks_signature_after_discovery() {
        let field = xenta_battery_field();
        assert_eq!(decode_hid_battery_report(&field, true, &[0x03, 0x55, 0x40, 0x01, 0x50]), Some(80));
        assert_eq!(decode_hid_battery_report(&field, true, &[0x03, 0x55, 0x40, 0x02, 0x50]), None);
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
            signature: None,
            status_check: None,
        };
        assert_eq!(decode_battery_payload(&field, &[73]), Some(73));
        assert_eq!(decode_battery_payload(&field, &[101]), None);
        assert_eq!(decode_battery_payload(&field, &[]), None);
    }
}
