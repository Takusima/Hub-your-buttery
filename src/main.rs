#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{anyhow, Context, Result};
use auto_launch::{AutoLaunchBuilder, WindowsEnableMode};
use directories::ProjectDirs;
use hidapi::{HidApi, HidDevice};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tinyfiledialogs::{input_box, message_box_ok, MessageBoxIcon};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

const APP_NAME: &str = "Hub-your-buttery";
const SCAN_TIME: Duration = Duration::from_secs(30);
const REPORT_BUFFER_SIZE: usize = 256;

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
    report_id: Option<u8>,
    report_length: usize,
    byte_offset: usize,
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
struct ByteCandidate {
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

fn enumerate_hid_candidates() -> Result<Vec<HidCandidate>> {
    let api = HidApi::new().context("HIDAPI не смогла перечислить устройства")?;
    let mut result = Vec::new();
    let mut seen = HashSet::new();

    for info in api.device_list() {
        // Do not open standard mouse/keyboard collections: only auxiliary HID interfaces.
        if matches!(info.usage_page(), 0x01 | 0x07) {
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

fn capture_input_reports(candidate: &HidCandidate) -> Result<Vec<Vec<u8>>> {
    let mut api = HidApi::new()?;
    let path = CString::new(candidate.path.as_bytes()).context("Некорректный HID path")?;
    let mut device = Some(api.open_path(&path).context("Не удалось открыть выбранный HID-интерфейс")?);
    let mut buffer = [0u8; REPORT_BUFFER_SIZE];
    let mut frames = Vec::new();
    let started = Instant::now();

    while started.elapsed() < SCAN_TIME && frames.len() < 5_000 {
        let read_result = match device.as_ref() {
            Some(handle) => handle.read_timeout(&mut buffer, 500),
            None => {
                let _ = api.refresh_devices();
                device = api.open_path(&path).ok();
                thread::sleep(Duration::from_millis(250));
                continue;
            }
        };

        match read_result {
            Ok(0) => {}
            Ok(length) => frames.push(buffer[..length].to_vec()),
            Err(_) => {
                // Power-cycling a receiver can invalidate its handle; reopen without writing.
                device = None;
            }
        }
    }
    Ok(frames)
}

fn find_matching_bytes(frames: &[Vec<u8>], current_percent: u8) -> Vec<ByteCandidate> {
    let mut matches: BTreeMap<(Option<u8>, usize, usize), usize> = BTreeMap::new();

    for frame in frames {
        for (offset, value) in frame.iter().copied().enumerate() {
            if value <= 100 && value.abs_diff(current_percent) <= 1 {
                let report_id = if offset == 0 { None } else { frame.first().copied() };
                *matches.entry((report_id, frame.len(), offset)).or_default() += 1;
            }
        }
    }

    let mut candidates: Vec<_> = matches
        .into_iter()
        .filter(|(_, hits)| *hits >= 3)
        .map(|((report_id, report_length, offset), hits)| ByteCandidate {
            report_id,
            report_length,
            offset,
            hits,
        })
        .collect();
    candidates.sort_by(|a, b| b.hits.cmp(&a.hits).then(a.offset.cmp(&b.offset)));
    candidates
}

fn add_device_flow(config: &AppConfig) -> Result<Option<SavedDevice>> {
    let devices = enumerate_hid_candidates()?;
    if devices.is_empty() {
        message_box_ok(
            APP_NAME,
            "Не найдено подходящих вспомогательных HID-интерфейсов. Подключи USB-ресивер и попробуй снова.",
            MessageBoxIcon::Warning,
        );
        return Ok(None);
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
        None => return Ok(None),
    };
    let index: usize = choice.trim().parse().context("Нужно ввести номер устройства")?;
    let selected = devices
        .get(index.checked_sub(1).ok_or_else(|| anyhow!("Номер начинается с 1"))?)
        .ok_or_else(|| anyhow!("Устройства с таким номером нет"))?;

    if config.devices.iter().any(|item| item.path == selected.path) {
        message_box_ok(APP_NAME, "Это HID-устройство уже добавлено.", MessageBoxIcon::Info);
        return Ok(None);
    }

    let current = match input_box(
        "Калибровка батареи",
        "Введи фактический заряд устройства в процентах (0–100). Сверь его с фирменной программой устройства:",
        "80",
    ) {
        Some(value) => value,
        None => return Ok(None),
    };
    let current_percent: u8 = current.trim().parse().context("Процент должен быть числом от 0 до 100")?;
    if current_percent > 100 {
        return Err(anyhow!("Процент должен быть в диапазоне 0–100"));
    }

    message_box_ok(
        "Сканирование HID",
        "Сейчас начнётся 30-секундный безопасный захват входящих отчётов. В течение этих 30 секунд выключи и снова включи устройство. Программа не отправляет команды ресиверу.",
        MessageBoxIcon::Info,
    );

    let frames = capture_input_reports(selected)?;
    let candidates = find_matching_bytes(&frames, current_percent);
    if candidates.is_empty() {
        message_box_ok(
            APP_NAME,
            "Не найден байт входящего отчёта, совпадающий с указанным зарядом. Возможно, устройство сообщает батарею через HID Feature Report или Bluetooth API; эта версия пока не поддерживает его протокол. Устройство не добавлено.",
            MessageBoxIcon::Warning,
        );
        return Ok(None);
    }

    let candidate_listing = candidates
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let report = item
                .report_id
                .map(|id| format!("ID {id:02X}"))
                .unwrap_or_else(|| "без Report ID".to_owned());
            format!(
                "{}. {report}, длина {}, байт {}, совпадений {}",
                index + 1,
                item.report_length,
                item.offset,
                item.hits
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let selected_byte = match input_box(
        "Выбор показателя батареи",
        &format!("Выбери байт, который соответствует известному уровню заряда:\n\n{candidate_listing}\n\nНомер:"),
        "1",
    ) {
        Some(value) => value,
        None => return Ok(None),
    };
    let byte_index: usize = selected_byte.trim().parse().context("Нужно ввести номер кандидата")?;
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
        report_id: byte.report_id,
        report_length: byte.report_length,
        byte_offset: byte.offset,
    }))
}

fn start_monitor(device: SavedDevice, sender: Sender<BatteryUpdate>) {
    thread::spawn(move || loop {
        let api = match HidApi::new() {
            Ok(api) => api,
            Err(_) => {
                thread::sleep(Duration::from_secs(3));
                continue;
            }
        };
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
        thread::sleep(Duration::from_secs(2));
    });
}

fn monitor_open_device(device_handle: &HidDevice, profile: &SavedDevice, sender: &Sender<BatteryUpdate>) {
    let mut buffer = [0u8; REPORT_BUFFER_SIZE];
    let mut last_sent = None;

    loop {
        match device_handle.read_timeout(&mut buffer, 1_000) {
            Ok(0) => continue,
            Ok(length) => {
                if length != profile.report_length {
                    continue;
                }
                if let Some(expected_id) = profile.report_id {
                    if buffer.first().copied() != Some(expected_id) {
                        continue;
                    }
                }
                let Some(percent) = buffer[..length].get(profile.byte_offset).copied() else {
                    continue;
                };
                if percent > 100 || last_sent == Some(percent) {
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
            }
            Err(_) => return,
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
    draw_digit(&mut pixels, 12, 12, 4, [230, 220, 255, 255]);
    Icon::from_rgba(pixels, 32, 32).expect("valid 32x32 RGBA icon")
}

fn render_device_icon(kind: DeviceKind, percent: Option<u8>) -> Icon {
    let mut pixels = vec![0u8; 32 * 32 * 4];
    match kind {
        DeviceKind::Mouse => draw_mouse(&mut pixels),
        DeviceKind::Headset => draw_headset(&mut pixels),
        DeviceKind::Other => draw_other(&mut pixels),
    }

    let text = percent.map(|value| format!("{value}")).unwrap_or_else(|| "--".to_owned());
    let glyph_width = 8;
    let total_width = text.len() * glyph_width - 2;
    let mut x = 31usize.saturating_sub(total_width);
    for character in text.chars() {
        if character.is_ascii_digit() {
            draw_digit(&mut pixels, x, 12, character.to_digit(10).unwrap() as usize, [242, 238, 255, 255]);
        } else {
            draw_dash(&mut pixels, x, 16, [242, 238, 255, 255]);
        }
        x += glyph_width;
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
    fill_rect(pixels, 3, 7, 10, 25, purple);
    fill_rect(pixels, 4, 8, 9, 24, [34, 24, 53, 255]);
    fill_rect(pixels, 6, 8, 7, 14, purple);
    fill_rect(pixels, 3, 15, 10, 16, purple);
}

fn draw_headset(pixels: &mut [u8]) {
    let purple = [165, 126, 255, 255];
    for (x, y) in [(3, 15), (3, 11), (4, 8), (6, 6), (8, 6), (10, 8), (11, 11), (11, 15)] {
        fill_rect(pixels, x, y, x + 2, y + 3, purple);
    }
    fill_rect(pixels, 2, 14, 6, 23, purple);
    fill_rect(pixels, 9, 14, 13, 23, purple);
}

fn draw_other(pixels: &mut [u8]) {
    fill_rect(pixels, 3, 7, 12, 25, [165, 126, 255, 255]);
    fill_rect(pixels, 6, 10, 9, 22, [34, 24, 42, 255]);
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
                fill_rect(pixels, x + col * 2, y + row * 2, x + col * 2 + 2, y + row * 2 + 2, color);
            }
        }
    }
}

fn draw_dash(pixels: &mut [u8], x: usize, y: usize, color: [u8; 4]) {
    fill_rect(pixels, x, y, x + 5, y + 2, color);
}

fn main() -> Result<()> {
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
        start_monitor(device, battery_tx.clone());
    }

    let menu = Menu::new();
    let add_item = MenuItem::new("Добавить устройство…", true, None);
    let quit_item = MenuItem::new("Выход", true, None);
    let separator = PredefinedMenuItem::separator();
    menu.append_items(&[&add_item, &separator, &quit_item])?;

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = proxy.send_event(UserEvent::Menu(event));
    })));

    let mut battery_state = HashMap::<String, u8>::new();
    let mut icons = Vec::<(String, TrayIcon)>::new();

    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(500));

        match event {
            Event::NewEvents(StartCause::Init) => {
                icons = build_tray_icons(&config.devices, &battery_state, &menu);
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                if event.id == *add_item.id() {
                    match add_device_flow(&config) {
                        Ok(Some(device)) => {
                            start_monitor(device.clone(), battery_tx.clone());
                            config.devices.push(device);
                            if let Err(error) = save_config(&path, &config) {
                                message_box_ok(
                                    APP_NAME,
                                    &format!("Не удалось сохранить устройство: {error:#}"),
                                    MessageBoxIcon::Error,
                                );
                            }
                            icons = build_tray_icons(&config.devices, &battery_state, &menu);
                        }
                        Ok(None) => {}
                        Err(error) => message_box_ok(
                            APP_NAME,
                            &format!("Не удалось добавить устройство:\n{error:#}"),
                            MessageBoxIcon::Error,
                        ),
                    }
                } else if event.id == *quit_item.id() {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::MainEventsCleared => {
                while let Ok(update) = battery_rx.try_recv() {
                    battery_state.insert(update.id.clone(), update.percent);
                    if let Some((_, tray)) = icons.iter().find(|(id, _)| id == &update.id) {
                        if let Some(device) = config.devices.iter().find(|item| item.id == update.id) {
                            let _ = tray.set_icon(Some(render_device_icon(device.kind, Some(update.percent))));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibration_finds_a_repeated_matching_byte() {
        let frames = vec![vec![0x04, 86, 2], vec![0x04, 86, 3], vec![0x04, 86, 4]];
        let candidates = find_matching_bytes(&frames, 86);
        assert!(candidates.iter().any(|item| {
            item.report_id == Some(0x04)
                && item.report_length == 3
                && item.offset == 1
                && item.hits == 3
        }));
    }

    #[test]
    fn calibration_does_not_invent_a_percentage() {
        let frames = vec![vec![0x04, 55], vec![0x04, 56], vec![0x04, 54]];
        assert!(find_matching_bytes(&frames, 86).is_empty());
    }
}
