#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

use anyhow::{anyhow, Context, Result};
use auto_launch::{AutoLaunchBuilder, WindowsEnableMode};
use directories::ProjectDirs;
use hidapi::{HidApi, HidDevice, MAX_REPORT_DESCRIPTOR_SIZE};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tinyfiledialogs::{input_box, message_box_ok, MessageBoxIcon};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

const APP_NAME: &str = "Hub-your-buttery";
const SCAN_TIME: Duration = Duration::from_secs(30);
const REPORT_BUFFER_SIZE: usize = 1024;
const FEATURE_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct AppConfig {
    devices: Vec<SavedDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedDevice {
    id: String,
    label: String,
    kind: DeviceKind,
    path: String,
    vendor_id: u16,
    product_id: u16,
    #[serde(default = "default_report_kind")]
    report_kind: ReportKind,
    #[serde(default)]
    report_id: Option<u8>,
    report_length: usize,
    byte_offset: usize,
    #[serde(default)]
    input_has_report_ids: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum DeviceKind {
    Mouse,
    Headset,
    Other,
}

impl DeviceKind {
    fn from_choice(value: &str) -> Option<Self> {
        match value.trim() {
            "1" => Some(Self::Mouse),
            "2" => Some(Self::Headset),
            "3" => Some(Self::Other),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum ReportKind {
    Input,
    Feature,
}

fn default_report_kind() -> ReportKind {
    ReportKind::Input
}

#[derive(Debug, Clone)]
struct HidCandidate {
    path: String,
    product_name: String,
    manufacturer: String,
    vendor_id: u16,
    product_id: u16,
    usage_page: u16,
    usage: u16,
}

#[derive(Debug, Clone)]
struct ReportDefinition {
    kind: ReportKind,
    report_id: Option<u8>,
    payload_length: usize,
}

#[derive(Debug, Default)]
struct ReportLayout {
    has_report_ids: bool,
    input_reports: Vec<ReportDefinition>,
    feature_reports: Vec<ReportDefinition>,
}

#[derive(Debug, Clone)]
struct CapturedReport {
    kind: ReportKind,
    report_id: Option<u8>,
    data: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ByteCandidate {
    kind: ReportKind,
    report_id: Option<u8>,
    report_length: usize,
    offset: usize,
    hits: usize,
}

#[derive(Debug)]
struct BatteryUpdate {
    id: String,
    percent: u8,
}

enum UserEvent {
    Menu(MenuEvent),
    DeviceListReady(Result<Vec<HidCandidate>>),
    ScanFinished {
        selected: HidCandidate,
        current_percent: u8,
        result: Result<(ReportLayout, Vec<CapturedReport>)>,
    },
}

fn config_path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("com", "Takusima", "HubYourButtery")
        .ok_or_else(|| anyhow!("Не удалось определить папку конфигурации"))?;
    fs::create_dir_all(dirs.config_dir())?;
    Ok(dirs.config_dir().join("devices.json"))
}

fn load_config(path: &PathBuf) -> Result<AppConfig> {
    if !path.exists() {
        return Ok(AppConfig::default());
    }

    let bytes = fs::read(path).context("Не удалось прочитать devices.json")?;
    serde_json::from_slice(&bytes).context("Некорректный devices.json")
}

fn save_config(path: &PathBuf, config: &AppConfig) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(config)?;
    fs::write(path, bytes).context("Не удалось сохранить devices.json")
}

fn enable_autostart() -> Result<()> {
    let exe = std::env::current_exe().context("Не удалось определить путь к программе")?;
    let exe = exe.to_string_lossy().to_string();

    let launcher = AutoLaunchBuilder::new()
        .set_app_name(APP_NAME)
        .set_app_path(&exe)
        .set_windows_enable_mode(WindowsEnableMode::CurrentUser)
        .build()
        .context("Не удалось подготовить автозапуск")?;

    if !launcher.is_enabled()? {
        launcher.enable().context("Не удалось включить автозапуск")?;
    }
    Ok(())
}

fn is_standard_pointer_or_keyboard(usage_page: u16, usage: u16) -> bool {
    usage_page == 0x07 || (usage_page == 0x01 && matches!(usage, 0x02 | 0x06))
}

fn enumerate_hid_candidates() -> Result<Vec<HidCandidate>> {
    let api = HidApi::new().context("HIDAPI не смогла перечислить устройства")?;
    let mut result = Vec::new();
    let mut seen = HashSet::new();

    for info in api.device_list() {
        // Keep auxiliary and vendor-defined collections, but never open the standard
        // keyboard or mouse collections that carry ordinary keystrokes or movement.
        if is_standard_pointer_or_keyboard(info.usage_page(), info.usage()) {
            continue;
        }

        let path = info.path().to_string_lossy().into_owned();
        if path.is_empty() || !seen.insert(path.clone()) {
            continue;
        }

        result.push(HidCandidate {
            path,
            product_name: info.product_string().unwrap_or("HID устройство").to_owned(),
            manufacturer: info.manufacturer_string().unwrap_or("").to_owned(),
            vendor_id: info.vendor_id(),
            product_id: info.product_id(),
            usage_page: info.usage_page(),
            usage: info.usage(),
        });
    }

    result.sort_by(|a, b| {
        a.product_name
            .cmp(&b.product_name)
            .then(a.vendor_id.cmp(&b.vendor_id))
            .then(a.product_id.cmp(&b.product_id))
    });
    Ok(result)
}

fn parse_report_descriptor(bytes: &[u8]) -> ReportLayout {
    #[derive(Clone, Copy, Default)]
    struct GlobalState {
        report_size: usize,
        report_count: usize,
        report_id: u8,
    }

    let mut layout = ReportLayout::default();
    let mut global = GlobalState::default();
    let mut global_stack = Vec::<GlobalState>::new();
    let mut report_bits = BTreeMap::<(ReportKind, u8), usize>::new();
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        let prefix = bytes[cursor];
        cursor += 1;

        if prefix == 0xFE {
            if cursor + 2 > bytes.len() {
                break;
            }
            let data_length = bytes[cursor] as usize;
            cursor = cursor.saturating_add(2 + data_length);
            continue;
        }

        let data_length = match prefix & 0x03 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };

        if cursor + data_length > bytes.len() {
            break;
        }

        let mut value = 0u32;
        for index in 0..data_length {
            value |= (bytes[cursor + index] as u32) << (index * 8);
        }
        cursor += data_length;

        let item_type = (prefix >> 2) & 0x03;
        let item_tag = (prefix >> 4) & 0x0F;

        if item_type == 1 {
            match item_tag {
                7 => global.report_size = value as usize,
                8 => {
                    global.report_id = value as u8;
                    layout.has_report_ids = true;
                }
                9 => global.report_count = value as usize,
                10 => global_stack.push(global),
                11 => {
                    if let Some(previous) = global_stack.pop() {
                        global = previous;
                    }
                }
                _ => {}
            }
        } else if item_type == 0 {
            let kind = match item_tag {
                8 => Some(ReportKind::Input),
                11 => Some(ReportKind::Feature),
                _ => None,
            };

            if let Some(kind) = kind {
                let bits = global
                    .report_size
                    .saturating_mul(global.report_count);
                let entry = report_bits.entry((kind, global.report_id)).or_default();
                *entry = entry.saturating_add(bits);
            }
        }
    }

    for ((kind, id), bits) in report_bits {
        let payload_length = bits.saturating_add(7) / 8;
        if payload_length == 0 || payload_length > REPORT_BUFFER_SIZE - 1 {
            continue;
        }

        let definition = ReportDefinition {
            kind,
            report_id: layout.has_report_ids.then_some(id),
            payload_length,
        };

        match kind {
            ReportKind::Input => layout.input_reports.push(definition),
            ReportKind::Feature => layout.feature_reports.push(definition),
        }
    }

    layout.input_reports.sort_by_key(|item| item.report_id);
    layout.feature_reports.sort_by_key(|item| item.report_id);
    layout
}

fn read_report_layout(device: &HidDevice) -> ReportLayout {
    let mut descriptor = [0u8; MAX_REPORT_DESCRIPTOR_SIZE];
    match device.get_report_descriptor(&mut descriptor) {
        Ok(length) => parse_report_descriptor(&descriptor[..length]),
        Err(_) => ReportLayout::default(),
    }
}

fn capture_reports(candidate: &HidCandidate) -> Result<(ReportLayout, Vec<CapturedReport>)> {
    let api = HidApi::new().context("Не удалось инициализировать HIDAPI")?;
    let path = CString::new(candidate.path.as_bytes()).context("Некорректный HID path")?;
    let device = api
        .open_path(&path)
        .context("Не удалось открыть выбранный HID-интерфейс")?;

    let layout = read_report_layout(&device);
    let mut buffer = [0u8; REPORT_BUFFER_SIZE];
    let mut frames = Vec::new();
    let started = Instant::now();
    let mut next_feature_poll = Instant::now();
    let mut input_available = true;

    while started.elapsed() < SCAN_TIME && frames.len() < 5_000 {
        if input_available {
            match device.read_timeout(&mut buffer, 200) {
                Ok(length) if length > 0 => {
                    let (report_id, data) = if layout.has_report_ids {
                        (Some(buffer[0]), buffer[1..length].to_vec())
                    } else {
                        (None, buffer[..length].to_vec())
                    };

                    if !data.is_empty() {
                        frames.push(CapturedReport {
                            kind: ReportKind::Input,
                            report_id,
                            data,
                        });
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    // Some interfaces have no interrupt-IN endpoint. Continue probing
                    // declared Feature Reports; only read operations are used here.
                    input_available = false;
                }
            }
        }

        if Instant::now() >= next_feature_poll {
            for report in &layout.feature_reports {
                let mut feature = vec![0u8; report.payload_length + 1];
                feature[0] = report.report_id.unwrap_or(0);

                if let Ok(length) = device.get_feature_report(&mut feature) {
                    if length > 1 && length <= feature.len() {
                        frames.push(CapturedReport {
                            kind: ReportKind::Feature,
                            report_id: report.report_id,
                            data: feature[1..length].to_vec(),
                        });
                    }
                }
            }
            next_feature_poll = Instant::now() + FEATURE_POLL_INTERVAL;
        }

        if !input_available {
            thread::sleep(Duration::from_millis(100));
        }
    }

    Ok((layout, frames))
}

fn find_matching_bytes(frames: &[CapturedReport], current_percent: u8) -> Vec<ByteCandidate> {
    let mut matches = BTreeMap::<(ReportKind, Option<u8>, usize, usize), usize>::new();

    for frame in frames {
        for (offset, value) in frame.data.iter().copied().enumerate() {
            if value <= 100 && value.abs_diff(current_percent) <= 1 {
                let key = (frame.kind, frame.report_id, frame.data.len(), offset);
                *matches.entry(key).or_default() += 1;
            }
        }
    }

    let mut candidates: Vec<_> = matches
        .into_iter()
        .filter(|(_, hits)| *hits >= 3)
        .map(
            |((kind, report_id, report_length, offset), hits)| ByteCandidate {
                kind,
                report_id,
                report_length,
                offset,
                hits,
            },
        )
        .collect();

    candidates.sort_by(|a, b| b.hits.cmp(&a.hits).then(a.offset.cmp(&b.offset)));
    candidates
}

fn prompt_and_start_scan(
    devices: Vec<HidCandidate>,
    config: &AppConfig,
    proxy: &EventLoopProxy<UserEvent>,
) -> Result<bool> {
    if devices.is_empty() {
        message_box_ok(
            APP_NAME,
            "Не найдено дополнительных HID-интерфейсов ресивера. Подключи USB-ресивер. Стандартные интерфейсы мыши и клавиатуры не открываются.",
            MessageBoxIcon::Warning,
        );
        return Ok(false);
    }

    let listing = devices
        .iter()
        .enumerate()
        .map(|(index, item)| {
            format!(
                "{}. {} {}  VID:{:04X} PID:{:04X}  Usage:{:04X}:{:04X}",
                index + 1,
                item.manufacturer,
                item.product_name,
                item.vendor_id,
                item.product_id,
                item.usage_page,
                item.usage
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let choice = match input_box(
        "Добавить устройство",
        &format!("Выбери HID-интерфейс ресивера по номеру:\n\n{listing}\n\nНомер:"),
        "1",
    ) {
        Some(value) => value,
        None => return Ok(false),
    };

    let index: usize = choice
        .trim()
        .parse()
        .context("Нужно ввести номер устройства из списка")?;
    let selected = devices
        .get(index.checked_sub(1).ok_or_else(|| anyhow!("Номер начинается с 1"))?)
        .ok_or_else(|| anyhow!("Устройства с таким номером нет"))?;

    if config.devices.iter().any(|item| item.path == selected.path) {
        message_box_ok(APP_NAME, "Этот HID-интерфейс уже добавлен.", MessageBoxIcon::Info);
        return Ok(false);
    }

    let current = match input_box(
        "Калибровка батареи",
        "Введи фактический заряд устройства в процентах (0–100). Сверь его с фирменной программой устройства:",
        "80",
    ) {
        Some(value) => value,
        None => return Ok(false),
    };

    let current_percent: u8 = current
        .trim()
        .parse()
        .context("Процент должен быть числом от 0 до 100")?;
    if current_percent > 100 {
        return Err(anyhow!("Процент должен быть в диапазоне 0–100"));
    }

    message_box_ok(
        "Сканирование HID",
        "Начнётся 30-секундный безопасный захват Input Reports и чтение объявленных Feature Reports. Во время сканирования выключи и снова включи устройство. Программа не отправляет Output Reports и не меняет настройки устройства.",
        MessageBoxIcon::Info,
    );

    let selected = selected.clone();
    let worker_selected = selected.clone();
    let worker_proxy = proxy.clone();

    thread::Builder::new()
        .name("scan-device".to_owned())
        .spawn(move || {
            let result = capture_reports(&worker_selected);
            let _ = worker_proxy.send_event(UserEvent::ScanFinished {
                selected: worker_selected,
                current_percent,
                result,
            });
        })
        .context("Не удалось запустить сканирование устройства")?;

    Ok(true)
}

fn finish_add_device_flow(
    selected: HidCandidate,
    current_percent: u8,
    layout: ReportLayout,
    frames: Vec<CapturedReport>,
) -> Result<Option<SavedDevice>> {
    let candidates = find_matching_bytes(&frames, current_percent);

    if candidates.is_empty() {
        let explanation = if layout.feature_reports.is_empty() {
            "Не найдено совпадающего поля батареи. HID-интерфейс не объявил Feature Reports, а входящие отчёты не содержат устойчивого значения, похожего на введённый процент. Возможно, нужен Bluetooth API или фирменный протокол."
        } else {
            "Не найдено совпадающего поля батареи ни во входящих, ни в читаемых Feature Reports. Возможно, нужен Bluetooth API или фирменный протокол."
        };
        message_box_ok(APP_NAME, explanation, MessageBoxIcon::Warning);
        return Ok(None);
    }

    let candidate_listing = candidates
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let report = item
                .report_id
                .map(|id| format!("ID {id:02X}"))
                .unwrap_or_else(|| "без ID".to_owned());
            format!(
                "{}. {:?} {report}, длина {}, байт {}, совпадений {}",
                index + 1,
                item.kind,
                item.report_length,
                item.offset,
                item.hits
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let selected_byte = match input_box(
        "Выбор поля батареи",
        &format!("Выбери поле, совпадающее с известным зарядом:\n\n{candidate_listing}\n\nНомер:"),
        "1",
    ) {
        Some(value) => value,
        None => return Ok(None),
    };

    let byte_index: usize = selected_byte
        .trim()
        .parse()
        .context("Нужно ввести номер кандидата")?;
    let byte = candidates
        .get(byte_index.checked_sub(1).ok_or_else(|| anyhow!("Номер начинается с 1"))?)
        .ok_or_else(|| anyhow!("Кандидата с таким номером нет"))?;

    let kind_choice = match input_box(
        "Тип устройства",
        "1 — мышь\n2 — наушники\n3 — другое устройство\n\nНомер:",
        "1",
    ) {
        Some(value) => value,
        None => return Ok(None),
    };
    let kind = DeviceKind::from_choice(&kind_choice)
        .ok_or_else(|| anyhow!("Выбери 1, 2 или 3"))?;

    let label = match input_box("Название", "Как назвать устройство в трее?", &selected.product_name) {
        Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
        Some(_) => selected.product_name.clone(),
        None => return Ok(None),
    };

    Ok(Some(SavedDevice {
        id: selected.path.clone(),
        label,
        kind,
        path: selected.path.clone(),
        vendor_id: selected.vendor_id,
        product_id: selected.product_id,
        report_kind: byte.kind,
        report_id: byte.report_id,
        report_length: byte.report_length,
        byte_offset: byte.offset,
        input_has_report_ids: layout.has_report_ids,
    }))
}

fn start_monitor(device: SavedDevice, sender: Sender<BatteryUpdate>) -> Result<()> {
    thread::Builder::new()
        .name(format!("battery-{:04x}-{:04x}", device.vendor_id, device.product_id))
        .spawn(move || {
            loop {
                let mut api = match HidApi::new() {
                    Ok(api) => api,
                    Err(_) => {
                        thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                };

                let _ = api.refresh_devices();
                let path = match CString::new(device.path.as_bytes()) {
                    Ok(path) => path,
                    Err(_) => return,
                };

                let handle = match api.open_path(&path) {
                    Ok(handle) => handle,
                    Err(_) => {
                        thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                };

                monitor_open_device(&handle, &device, &sender);
                drop(handle);
                drop(api);
                thread::sleep(Duration::from_secs(2));
            }
        })
        .context("Не удалось запустить поток чтения батареи")?;

    Ok(())
}

fn monitor_open_device(
    device_handle: &HidDevice,
    profile: &SavedDevice,
    sender: &Sender<BatteryUpdate>,
) {
    let mut last_sent = None;

    loop {
        let percent = match profile.report_kind {
            ReportKind::Input => {
                let mut buffer = [0u8; REPORT_BUFFER_SIZE];
                match device_handle.read_timeout(&mut buffer, 1_000) {
                    Ok(0) => continue,
                    Ok(length) => {
                        let data = if profile.input_has_report_ids {
                            if Some(buffer[0]) != profile.report_id {
                                continue;
                            }
                            &buffer[1..length]
                        } else {
                            &buffer[..length]
                        };

                        if data.len() != profile.report_length {
                            continue;
                        }
                        data.get(profile.byte_offset).copied()
                    }
                    Err(_) => return,
                }
            }
            ReportKind::Feature => {
                let mut buffer = vec![0u8; profile.report_length + 1];
                buffer[0] = profile.report_id.unwrap_or(0);

                match device_handle.get_feature_report(&mut buffer) {
                    Ok(length) if length > 1 && length <= buffer.len() => {
                        let data = &buffer[1..length];
                        if data.len() != profile.report_length {
                            thread::sleep(FEATURE_POLL_INTERVAL);
                            continue;
                        }
                        data.get(profile.byte_offset).copied()
                    }
                    Ok(_) => {
                        thread::sleep(FEATURE_POLL_INTERVAL);
                        continue;
                    }
                    Err(_) => return,
                }
            }
        };

        let Some(percent) = percent else {
            thread::sleep(FEATURE_POLL_INTERVAL);
            continue;
        };

        if percent > 100 || last_sent == Some(percent) {
            if profile.report_kind == ReportKind::Feature {
                thread::sleep(FEATURE_POLL_INTERVAL);
            }
            continue;
        }

        if sender
            .send(BatteryUpdate {
                id: profile.id.clone(),
                percent,
            })
            .is_err()
        {
            return;
        }

        last_sent = Some(percent);
        if profile.report_kind == ReportKind::Feature {
            thread::sleep(FEATURE_POLL_INTERVAL);
        }
    }
}

fn build_tray_icons(
    devices: &[SavedDevice],
    state: &HashMap<String, u8>,
    menu: &Menu,
) -> Vec<(String, TrayIcon)> {
    let mut icons = Vec::with_capacity(devices.len() + 1);

    if devices.is_empty() {
        if let Ok(icon) = TrayIconBuilder::new()
            .with_icon(render_hub_icon())
            .with_tooltip(APP_NAME)
            .with_menu(Box::new(menu.clone()))
            .build()
        {
            icons.push(("__hub__".to_owned(), icon));
        }
        return icons;
    }

    for device in devices {
        let percent = state.get(&device.id).copied();
        let tooltip = match percent {
            Some(value) => format!("{} — {}%", device.label, value),
            None => format!("{} — заряд пока не получен", device.label),
        };

        if let Ok(icon) = TrayIconBuilder::new()
            .with_icon(render_device_icon(device.kind, percent))
            .with_tooltip(tooltip)
            .with_menu(Box::new(menu.clone()))
            .build()
        {
            icons.push((device.id.clone(), icon));
        }
    }

    icons
}

fn render_hub_icon() -> Icon {
    let mut pixels = vec![0u8; 32 * 32 * 4];
    fill_rect(&mut pixels, 5, 5, 27, 27, [105, 66, 190, 255]);
    fill_rect(&mut pixels, 9, 9, 23, 23, [28, 20, 42, 255]);
    draw_digit(&mut pixels, 14, 13, 4, [230, 220, 255, 255]);
    Icon::from_rgba(pixels, 32, 32).expect("valid 32x32 RGBA icon")
}

fn render_device_icon(kind: DeviceKind, percent: Option<u8>) -> Icon {
    let mut pixels = vec![0u8; 32 * 32 * 4];

    match kind {
        DeviceKind::Mouse => draw_mouse(&mut pixels),
        DeviceKind::Headset => draw_headset(&mut pixels),
        DeviceKind::Other => draw_other(&mut pixels),
    }

    let text = percent
        .map(|value| format!("{value}%"))
        .unwrap_or_else(|| "--%".to_owned());
    let start_x = 31usize.saturating_sub(text.len() * 4);
    let color = [242, 238, 255, 255];

    for (index, character) in text.chars().enumerate() {
        let x = start_x + index * 4;
        if let Some(digit) = character.to_digit(10) {
            draw_digit(&mut pixels, x, 13, digit as usize, color);
        } else if character == '%' {
            draw_percent(&mut pixels, x, 13, color);
        } else {
            draw_dash(&mut pixels, x, 15, color);
        }
    }

    Icon::from_rgba(pixels, 32, 32).expect("valid 32x32 RGBA icon")
}

fn put_pixel(pixels: &mut [u8], x: usize, y: usize, color: [u8; 4]) {
    if x >= 32 || y >= 32 {
        return;
    }
    let index = (y * 32 + x) * 4;
    pixels[index..index + 4].copy_from_slice(&color);
}

fn fill_rect(pixels: &mut [u8], x1: usize, y1: usize, x2: usize, y2: usize, color: [u8; 4]) {
    for y in y1..y2 {
        for x in x1..x2 {
            put_pixel(pixels, x, y, color);
        }
    }
}

fn draw_mouse(pixels: &mut [u8]) {
    let purple = [165, 126, 255, 255];
    fill_rect(pixels, 3, 6, 13, 26, purple);
    fill_rect(pixels, 5, 8, 11, 24, [34, 24, 53, 255]);
    fill_rect(pixels, 7, 8, 9, 14, purple);
    fill_rect(pixels, 3, 15, 13, 17, purple);
}

fn draw_headset(pixels: &mut [u8]) {
    let purple = [165, 126, 255, 255];
    for (x, y) in [
        (4, 14),
        (4, 10),
        (6, 7),
        (8, 5),
        (10, 7),
        (12, 10),
        (12, 14),
    ] {
        fill_rect(pixels, x, y, x + 2, y + 3, purple);
    }
    fill_rect(pixels, 3, 14, 7, 24, purple);
    fill_rect(pixels, 11, 14, 15, 24, purple);
}

fn draw_other(pixels: &mut [u8]) {
    fill_rect(pixels, 3, 7, 13, 25, [165, 126, 255, 255]);
    fill_rect(pixels, 6, 10, 10, 22, [34, 24, 42, 255]);
}

fn draw_digit(pixels: &mut [u8], x: usize, y: usize, digit: usize, color: [u8; 4]) {
    const FONT: [[u8; 5]; 10] = [
        [0b111, 0b101, 0b101, 0b101, 0b111],
        [0b010, 0b110, 0b010, 0b010, 0b111],
        [0b111, 0b001, 0b111, 0b100, 0b111],
        [0b111, 0b001, 0b111, 0b001, 0b111],
        [0b101, 0b101, 0b111, 0b001, 0b001],
        [0b111, 0b100, 0b111, 0b001, 0b111],
        [0b111, 0b100, 0b111, 0b101, 0b111],
        [0b111, 0b001, 0b010, 0b010, 0b010],
        [0b111, 0b101, 0b111, 0b101, 0b111],
        [0b111, 0b101, 0b111, 0b001, 0b111],
    ];

    for (row, bits) in FONT[digit].iter().enumerate() {
        for col in 0..3 {
            if bits & (1 << (2 - col)) != 0 {
                put_pixel(pixels, x + col, y + row, color);
            }
        }
    }
}

fn draw_percent(pixels: &mut [u8], x: usize, y: usize, color: [u8; 4]) {
    put_pixel(pixels, x, y, color);
    put_pixel(pixels, x + 2, y + 4, color);
    put_pixel(pixels, x + 1, y + 1, color);
    put_pixel(pixels, x + 1, y + 2, color);
    put_pixel(pixels, x + 1, y + 3, color);
}

fn draw_dash(pixels: &mut [u8], x: usize, y: usize, color: [u8; 4]) {
    fill_rect(pixels, x, y, x + 3, y + 1, color);
}

fn run() -> Result<()> {
    if !cfg!(windows) {
        return Err(anyhow!("Hub-your-buttery предназначен для Windows 10/11"));
    }

    let path = config_path()?;
    let mut config = load_config(&path)?;

    if let Err(error) = enable_autostart() {
        message_box_ok(
            APP_NAME,
            &format!("Автозапуск не включён: {error:#}"),
            MessageBoxIcon::Warning,
        );
    }

    let (battery_tx, battery_rx) = mpsc::channel::<BatteryUpdate>();
    for device in config.devices.clone() {
        start_monitor(device, battery_tx.clone())?;
    }

    let menu = Menu::new();
    let add_item = MenuItem::new("Добавить устройство…", true, None);
    let quit_item = MenuItem::new("Выход", true, None);
    let separator = PredefinedMenuItem::separator();
    menu.append_items(&[&add_item, &separator, &quit_item])?;

    let mut builder = EventLoopBuilder::<UserEvent>::with_user_event();
    let event_loop = builder.build();
    let proxy = event_loop.create_proxy();
    let menu_proxy = proxy.clone();

    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = menu_proxy.send_event(UserEvent::Menu(event));
    })));

    let mut battery_state = HashMap::<String, u8>::new();
    let mut icons = Vec::<(String, TrayIcon)>::new();
    let mut adding_device = false;

    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(500));

        match event {
            Event::NewEvents(StartCause::Init) => {
                icons = build_tray_icons(&config.devices, &battery_state, &menu);
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                if event.id() == add_item.id() && !adding_device {
                    adding_device = true;
                    let worker_proxy = proxy.clone();

                    let worker = thread::Builder::new()
                        .name("enumerate-hid".to_owned())
                        .spawn(move || {
                            let result = enumerate_hid_candidates();
                            let _ = worker_proxy.send_event(UserEvent::DeviceListReady(result));
                        });

                    if let Err(error) = worker {
                        adding_device = false;
                        message_box_ok(
                            APP_NAME,
                            &format!("Не удалось запустить поиск устройств: {error}"),
                            MessageBoxIcon::Error,
                        );
                    }
                } else if event.id() == quit_item.id() {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::DeviceListReady(result)) => {
                match result {
                    Ok(devices) => match prompt_and_start_scan(devices, &config, &proxy) {
                        Ok(true) => {}
                        Ok(false) => adding_device = false,
                        Err(error) => {
                            adding_device = false;
                            message_box_ok(
                                APP_NAME,
                                &format!("Не удалось добавить устройство:\n{error:#}"),
                                MessageBoxIcon::Error,
                            );
                        }
                    },
                    Err(error) => {
                        adding_device = false;
                        message_box_ok(
                            APP_NAME,
                            &format!("Не удалось прочитать список HID-устройств:\n{error:#}"),
                            MessageBoxIcon::Error,
                        );
                    }
                }
            }
            Event::UserEvent(UserEvent::ScanFinished {
                selected,
                current_percent,
                result,
            }) => {
                adding_device = false;

                match result {
                    Ok((layout, frames)) => {
                        match finish_add_device_flow(selected, current_percent, layout, frames) {
                            Ok(Some(device)) => {
                                config.devices.push(device.clone());
                                if let Err(error) = save_config(&path, &config) {
                                    config.devices.pop();
                                    message_box_ok(
                                        APP_NAME,
                                        &format!("Не удалось сохранить устройство: {error:#}"),
                                        MessageBoxIcon::Error,
                                    );
                                } else if let Err(error) = start_monitor(device, battery_tx.clone()) {
                                    message_box_ok(
                                        APP_NAME,
                                        &format!("Устройство сохранено, но монитор не запустился: {error:#}"),
                                        MessageBoxIcon::Error,
                                    );
                                }
                                icons = build_tray_icons(&config.devices, &battery_state, &menu);
                            }
                            Ok(None) => {}
                            Err(error) => message_box_ok(
                                APP_NAME,
                                &format!("Не удалось завершить добавление устройства:\n{error:#}"),
                                MessageBoxIcon::Error,
                            ),
                        }
                    }
                    Err(error) => message_box_ok(
                        APP_NAME,
                        &format!("Не удалось просканировать устройство:\n{error:#}"),
                        MessageBoxIcon::Error,
                    ),
                }
            }
            Event::MainEventsCleared => {
                while let Ok(update) = battery_rx.try_recv() {
                    battery_state.insert(update.id.clone(), update.percent);
                    if let Some((_, tray)) = icons.iter().find(|(id, _)| id == &update.id) {
                        if let Some(device) = config.devices.iter().find(|item| item.id == update.id) {
                            let _ = tray.set_icon(Some(render_device_icon(
                                device.kind,
                                Some(update.percent),
                            )));
                            let tooltip = format!("{} — {}%", device.label, update.percent);
                            let _ = tray.set_tooltip(Some(tooltip.as_str()));
                        }
                    }
                }
            }
            _ => {}
        }
    });
}

fn main() {
    if let Err(error) = run() {
        message_box_ok(
            APP_NAME,
            &format!("Приложение завершилось с ошибкой:\n{error:#}"),
            MessageBoxIcon::Error,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_descriptor_finds_input_and_feature_report_lengths() {
        // One 2-byte input report and one 4-byte feature report, both using ID 4.
        let descriptor = [
            0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x04, 0x75, 0x08, 0x95, 0x02, 0x81,
            0x02, 0x75, 0x08, 0x95, 0x04, 0xB1, 0x02, 0xC0,
        ];

        let layout = parse_report_descriptor(&descriptor);
        assert!(layout.has_report_ids);
        assert_eq!(layout.input_reports.len(), 1);
        assert_eq!(layout.feature_reports.len(), 1);
        assert_eq!(layout.input_reports[0].report_id, Some(4));
        assert_eq!(layout.input_reports[0].payload_length, 2);
        assert_eq!(layout.feature_reports[0].payload_length, 4);
    }

    #[test]
    fn report_descriptor_supports_unnumbered_input_report() {
        let descriptor = [0x75, 0x08, 0x95, 0x01, 0x81, 0x02];
        let layout = parse_report_descriptor(&descriptor);

        assert!(!layout.has_report_ids);
        assert_eq!(layout.input_reports.len(), 1);
        assert_eq!(layout.input_reports[0].report_id, None);
        assert_eq!(layout.input_reports[0].payload_length, 1);
    }

    #[test]
    fn calibration_finds_a_repeated_matching_input_byte() {
        let frames = vec![
            CapturedReport {
                kind: ReportKind::Input,
                report_id: Some(4),
                data: vec![86, 2],
            },
            CapturedReport {
                kind: ReportKind::Input,
                report_id: Some(4),
                data: vec![86, 3],
            },
            CapturedReport {
                kind: ReportKind::Input,
                report_id: Some(4),
                data: vec![86, 4],
            },
        ];

        let candidates = find_matching_bytes(&frames, 86);
        assert!(candidates.iter().any(|item| {
            item.kind == ReportKind::Input
                && item.report_id == Some(4)
                && item.report_length == 2
                && item.offset == 0
                && item.hits == 3
        }));
    }

    #[test]
    fn calibration_does_not_invent_a_percentage() {
        let frames = vec![
            CapturedReport {
                kind: ReportKind::Input,
                report_id: Some(4),
                data: vec![55],
            },
            CapturedReport {
                kind: ReportKind::Input,
                report_id: Some(4),
                data: vec![56],
            },
            CapturedReport {
                kind: ReportKind::Input,
                report_id: Some(4),
                data: vec![54],
            },
        ];

        assert!(find_matching_bytes(&frames, 86).is_empty());
    }

    #[test]
    fn standard_mouse_and_keyboard_collections_are_skipped_only() {
        assert!(is_standard_pointer_or_keyboard(0x01, 0x02));
        assert!(is_standard_pointer_or_keyboard(0x07, 0x06));
        assert!(!is_standard_pointer_or_keyboard(0xFF00, 0x01));
        assert!(!is_standard_pointer_or_keyboard(0x01, 0x80));
    }
}
