#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

use anyhow::{anyhow, Context, Result};
use auto_launch::{AutoLaunchBuilder, WindowsEnableMode};
use directories::ProjectDirs;
use eframe::egui;
use hidapi::{HidApi, HidDevice, MAX_REPORT_DESCRIPTOR_SIZE};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
mod taskbar_widget;
use std::thread;
use std::time::{Duration, Instant};

const APP_NAME: &str = "Hub-your-buttery";
const SCAN_TIME: Duration = Duration::from_secs(30);
const REPORT_BUFFER_SIZE: usize = 1024;
const FEATURE_POLL_INTERVAL: Duration = Duration::from_secs(1);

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
    #[serde(default = "default_report_kind")] report_kind: ReportKind,
    #[serde(default)] report_id: Option<u8>,
    report_length: usize, byte_offset: usize,
    #[serde(default)] input_has_report_ids: bool,
    #[serde(skip)] battery: Option<u8>,
    #[serde(skip)] connected: bool,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum ReportKind { Input, Feature }
fn default_report_kind() -> ReportKind { ReportKind::Input }
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
enum DeviceKind { Mouse, Headset, Other }

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
enum DeviceTransport {
    #[default]
    Hid,
    BluetoothLe,
}
#[derive(Debug, Clone)]
struct HidCandidate {
    path: String, product_name: String, manufacturer: String,
    vendor_id: u16, product_id: u16, usage_page: u16, usage: u16,
}
#[derive(Debug, Clone)]
struct ReportDefinition { report_id: Option<u8>, payload_length: usize }
#[derive(Debug, Default)]
struct ReportLayout {
    has_report_ids: bool,
    input_reports: Vec<ReportDefinition>,
    feature_reports: Vec<ReportDefinition>,
}
#[derive(Debug, Clone)]
struct CapturedReport { kind: ReportKind, report_id: Option<u8>, data: Vec<u8> }
#[derive(Debug, Clone)]
struct ByteCandidate { kind: ReportKind, report_id: Option<u8>, report_length: usize, offset: usize, hits: usize }
#[derive(Debug, Clone)]
struct BatteryUpdate { id: String, percent: u8 }
#[derive(Debug, Clone)]
struct BleCandidate { address: String, name: String }
#[derive(Debug)]
enum UiMessage {
    Candidates(Result<Vec<HidCandidate>, String>),
    AutoDetected(Result<Vec<HidCandidate>, String>),
    BleCandidates(Result<Vec<BleCandidate>, String>),
    Scan(ScanResult),
    ChannelCheck(Result<String, String>),
}
#[derive(Debug)]
struct ScanResult {
    selected: HidCandidate, current_percent: u8, layout: ReportLayout,
    frames: Vec<CapturedReport>, error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppPage { Overview, Devices, Connect, Settings }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionMode { Usb, BluetoothLe }

#[derive(Debug, Default)]
struct ChannelCheckReport {
    input_report_count: usize,
    feature_report_count: usize,
    input_frames: usize,
    feature_reads: usize,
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
                Err(_) => return,
            };
            runtime.block_on(async move {
                let manager = match Manager::new().await {
                    Ok(manager) => manager,
                    Err(_) => return,
                };
                loop {
                    if let Ok(adapters) = manager.adapters().await {
                        'adapters: for adapter in adapters {
                            let Ok(peripherals) = adapter.peripherals().await else { continue; };
                            let Some(peripheral) = peripherals.into_iter()
                                .find(|candidate| candidate.address().to_string().eq_ignore_ascii_case(&profile.path))
                            else { continue; };

                            let connected = peripheral.is_connected().await.unwrap_or(false);
                            if !connected && peripheral.connect().await.is_err() { continue; }
                            if peripheral.discover_services().await.is_ok() {
                                let battery = peripheral.characteristics().into_iter()
                                    .find(|characteristic| characteristic.uuid == BATTERY_LEVEL_UUID);
                                if let Some(characteristic) = battery {
                                    if let Ok(data) = peripheral.read(&characteristic).await {
                                        if let Some(&level) = data.first().filter(|&&value| value <= 100) {
                                            if sender.send(BatteryUpdate { id: profile.id.clone(), percent: level }).is_err() {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                            break 'adapters;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(20)).await;
                }
            });
        })
        .context("Не удалось запустить Bluetooth-монитор")?;
    Ok(())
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
fn is_standard_pointer_or_keyboard(page:u16,usage:u16)->bool{
    page==0x07 || (page==0x01 && matches!(usage,0x02|0x06))
}
fn enumerate_hid_candidates()->Result<Vec<HidCandidate>>{
    let api=HidApi::new().context("HIDAPI не смогла перечислить устройства")?;
    let mut out=Vec::new(); let mut seen=HashSet::new();
    for info in api.device_list(){
        if is_standard_pointer_or_keyboard(info.usage_page(),info.usage()){continue;}
        let path=info.path().to_string_lossy().into_owned();
        if path.is_empty()||!seen.insert(path.clone()){continue;}
        out.push(HidCandidate{path,product_name:info.product_string().unwrap_or("HID устройство").to_owned(),
            manufacturer:info.manufacturer_string().unwrap_or("").to_owned(),vendor_id:info.vendor_id(),
            product_id:info.product_id(),usage_page:info.usage_page(),usage:info.usage()});
    }
    out.sort_by(|a,b|a.product_name.cmp(&b.product_name).then(a.vendor_id.cmp(&b.vendor_id)).then(a.product_id.cmp(&b.product_id)));
    Ok(out)
}
fn parse_report_descriptor(bytes:&[u8])->ReportLayout{
    #[derive(Clone,Copy,Default)] struct Global{size:usize,count:usize,id:u8}
    let mut layout=ReportLayout::default();let mut global=Global::default();let mut stack=Vec::<Global>::new();
    let mut bits=BTreeMap::<(ReportKind,u8),usize>::new();let mut i=0;
    while i<bytes.len(){
        let prefix=bytes[i];i+=1;
        if prefix==0xFE{if i+2>bytes.len(){break;}let n=bytes[i] as usize;i=i.saturating_add(2+n);continue;}
        let n=match prefix&3{0=>0,1=>1,2=>2,_=>4};if i+n>bytes.len(){break;}
        let mut v=0u32;for j in 0..n{v|=(bytes[i+j] as u32)<<(j*8);}i+=n;
        let typ=(prefix>>2)&3;let tag=(prefix>>4)&15;
        if typ==1{match tag{7=>global.size=v as usize,8=>{global.id=v as u8;layout.has_report_ids=true;},9=>global.count=v as usize,10=>stack.push(global),11=>if let Some(g)=stack.pop(){global=g;},_=>{}}}
        else if typ==0{
            let kind=match tag{8=>Some(ReportKind::Input),11=>Some(ReportKind::Feature),_=>None};
            if let Some(k)=kind{let entry=bits.entry((k,global.id)).or_default();*entry=entry.saturating_add(global.size.saturating_mul(global.count));}
        }
    }
    for ((kind,id),total) in bits{
        let len=total.saturating_add(7)/8;if len==0||len>REPORT_BUFFER_SIZE-1{continue;}
        let def=ReportDefinition{report_id:layout.has_report_ids.then_some(id),payload_length:len};
        match kind{ReportKind::Input=>layout.input_reports.push(def),ReportKind::Feature=>layout.feature_reports.push(def)}
    }
    layout
}
fn read_report_layout(device:&HidDevice)->ReportLayout{
    let mut descriptor=[0u8;MAX_REPORT_DESCRIPTOR_SIZE];
    match device.get_report_descriptor(&mut descriptor){Ok(n)=>parse_report_descriptor(&descriptor[..n]),Err(_)=>ReportLayout::default()}
}
fn capture_reports(candidate:&HidCandidate)->Result<(ReportLayout,Vec<CapturedReport>)>{
    let api=HidApi::new().context("Не удалось инициализировать HIDAPI")?;
    let path=CString::new(candidate.path.as_bytes()).context("Некорректный HID path")?;
    let device=api.open_path(&path).context("Не удалось открыть выбранный HID-интерфейс")?;
    let layout=read_report_layout(&device);let mut buffer=[0u8;REPORT_BUFFER_SIZE];let mut frames=Vec::new();
    let start=Instant::now();let mut next_feature=Instant::now();let mut input=true;
    while start.elapsed()<SCAN_TIME&&frames.len()<5000{
        if input{match device.read_timeout(&mut buffer,200){
            Ok(n) if n>0=>{let (id,data)=if layout.has_report_ids{(Some(buffer[0]),buffer[1..n].to_vec())}else{(None,buffer[..n].to_vec())};if !data.is_empty(){frames.push(CapturedReport{kind:ReportKind::Input,report_id:id,data});}}
            Ok(_)=>{},Err(_)=>input=false,
        }}
        if Instant::now()>=next_feature{
            for report in &layout.feature_reports{
                let mut feature=vec![0u8;report.payload_length+1];feature[0]=report.report_id.unwrap_or(0);
                if let Ok(n)=device.get_feature_report(&mut feature){if n>1&&n<=feature.len(){frames.push(CapturedReport{kind:ReportKind::Feature,report_id:report.report_id,data:feature[1..n].to_vec()});}}
            }
            next_feature=Instant::now()+FEATURE_POLL_INTERVAL;
        }
        if !input{thread::sleep(Duration::from_millis(100));}
    }
    Ok((layout,frames))
}
fn find_matching_bytes(frames:&[CapturedReport],current:u8)->Vec<ByteCandidate>{
    let mut counts=BTreeMap::<(ReportKind,Option<u8>,usize,usize),usize>::new();
    for frame in frames{for (offset,value) in frame.data.iter().copied().enumerate(){
        if value<=100&&value.abs_diff(current)<=1{*counts.entry((frame.kind,frame.report_id,frame.data.len(),offset)).or_default()+=1;}
    }}
    let mut out:Vec<_>=counts.into_iter().filter(|(_,hits)|*hits>=3)
        .map(|((kind,report_id,report_length,offset),hits)|ByteCandidate{kind,report_id,report_length,offset,hits}).collect();
    out.sort_by(|a,b|b.hits.cmp(&a.hits).then(a.offset.cmp(&b.offset)));out
}
fn check_hid_channel(candidate: &HidCandidate) -> Result<ChannelCheckReport> {
    let api = HidApi::new().context("Не удалось инициализировать HIDAPI")?;
    let path = CString::new(candidate.path.as_bytes()).context("Некорректный HID path")?;
    let device = api.open_path(&path).context("Не удалось открыть HID-интерфейс приёмника")?;
    let layout = read_report_layout(&device);
    let mut report = ChannelCheckReport {
        input_report_count: layout.input_reports.len(),
        feature_report_count: layout.feature_reports.len(),
        ..Default::default()
    };

    let started = Instant::now();
    let mut next_feature_read = Instant::now();
    let mut input_available = !layout.input_reports.is_empty();
    let mut buffer = [0u8; REPORT_BUFFER_SIZE];

    while started.elapsed() < Duration::from_secs(5) {
        if input_available {
            match device.read_timeout(&mut buffer, 200) {
                Ok(length) if length > 0 => report.input_frames += 1,
                Ok(_) => {}
                Err(_) => input_available = false,
            }
        }

        if Instant::now() >= next_feature_read {
            for definition in &layout.feature_reports {
                let mut feature = vec![0u8; definition.payload_length + 1];
                feature[0] = definition.report_id.unwrap_or(0);
                if device.get_feature_report(&mut feature).is_ok() {
                    report.feature_reads += 1;
                }
            }
            next_feature_read = Instant::now() + FEATURE_POLL_INTERVAL;
        }

        if !input_available {
            thread::sleep(Duration::from_millis(100));
        }
    }

    Ok(report)
}

fn channel_check_summary(candidate: &HidCandidate, report: &ChannelCheckReport) -> String {
    let result = if report.input_frames > 0 {
        format!("Канал связи подтверждён: получено HID Input-отчётов — {}.", report.input_frames)
    } else if report.feature_reads > 0 {
        format!("Канал связи отвечает: успешных чтений Feature Reports — {}.", report.feature_reads)
    } else if report.input_report_count + report.feature_report_count > 0 {
        "Интерфейс открыт, но данных не поступило. Во время проверки пошевели мышью или нажми кнопку устройства.".to_owned()
    } else {
        "Интерфейс открылся, но HID-отчёты не обнаружены. Этот канал пока нельзя подтвердить.".to_owned()
    };

    format!("{} · {} Input / {} Feature. {}", candidate.product_name,
        report.input_report_count, report.feature_report_count, result)
}

fn monitor_open_device(handle:&HidDevice,profile:&SavedDevice,sender:&Sender<BatteryUpdate>){
    let mut last=None;
    loop{
        let value=match profile.report_kind{
            ReportKind::Input=>{
                let mut b=[0u8;REPORT_BUFFER_SIZE];
                match handle.read_timeout(&mut b,1000){
                    Ok(0)=>continue,Ok(n)=>{
                        let data=if profile.input_has_report_ids{if Some(b[0])!=profile.report_id{continue;}&b[1..n]}else{&b[..n]};
                        if data.len()!=profile.report_length{continue;}data.get(profile.byte_offset).copied()
                    },Err(_)=>return,
                }
            }
            ReportKind::Feature=>{
                let mut b=vec![0u8;profile.report_length+1];b[0]=profile.report_id.unwrap_or(0);
                match handle.get_feature_report(&mut b){
                    Ok(n) if n>1&&n<=b.len()=>{let data=&b[1..n];if data.len()!=profile.report_length{thread::sleep(FEATURE_POLL_INTERVAL);continue;}data.get(profile.byte_offset).copied()}
                    Ok(_)=>{thread::sleep(FEATURE_POLL_INTERVAL);continue;},Err(_)=>return,
                }
            }
        };
        let Some(value)=value else{continue;};if value>100||last==Some(value){if profile.report_kind==ReportKind::Feature{thread::sleep(FEATURE_POLL_INTERVAL);}continue;}
        if sender.send(BatteryUpdate{id:profile.id.clone(),percent:value}).is_err(){return;}last=Some(value);
        if profile.report_kind==ReportKind::Feature{thread::sleep(FEATURE_POLL_INTERVAL);}
    }
}
fn start_monitor(profile:SavedDevice,sender:Sender<BatteryUpdate>)->Result<()>{
    thread::Builder::new().name(format!("battery-{:04x}-{:04x}",profile.vendor_id,profile.product_id)).spawn(move||loop{
        let mut api=match HidApi::new(){Ok(x)=>x,Err(_)=>{thread::sleep(Duration::from_secs(3));continue;}};let _=api.refresh_devices();
        let path=match CString::new(profile.path.as_bytes()){Ok(x)=>x,Err(_)=>return};
        let handle=match api.open_path(&path){Ok(x)=>x,Err(_)=>{thread::sleep(Duration::from_secs(3));continue;}};
        monitor_open_device(&handle,&profile,&sender);drop(handle);drop(api);thread::sleep(Duration::from_secs(2));
    }).context("Не удалось запустить монитор батареи")?;Ok(())
}

struct HubApp{
    config:AppConfig,path:PathBuf,page:AppPage,connection_mode:ConnectionMode,
    candidates:Vec<HidCandidate>,selected:usize,kind:usize,label:String,
    channel_checking:bool,channel_check_result:Option<String>,pending_remove:Option<String>,
    ble_candidates:Vec<BleCandidate>,selected_ble:usize,ble_scanning:bool,
    known_paths:HashSet<String>,last_auto_scan:Instant,
    newly_detected:Vec<HidCandidate>,
    last_detected_count:usize,
    last_scan_at:Option<Instant>,
    known_percent:String,byte_candidates:Vec<ByteCandidate>,selected_byte:usize,
    pending:Option<(HidCandidate,bool)>,status:String,scanning:bool,
    battery_rx:Receiver<BatteryUpdate>,battery_tx:Sender<BatteryUpdate>,
    ui_rx:Receiver<UiMessage>,ui_tx:Sender<UiMessage>,monitor_started:HashSet<String>,
    taskbar_snapshot:Arc<Mutex<Vec<taskbar_widget::TaskbarEntry>>>,
    taskbar_actions:Receiver<taskbar_widget::TaskbarAction>,
    exiting:bool,
    window_hidden:bool,
}
impl HubApp{
    fn new(config:AppConfig,path:PathBuf,battery_rx:Receiver<BatteryUpdate>,battery_tx:Sender<BatteryUpdate>,
        taskbar_snapshot:Arc<Mutex<Vec<taskbar_widget::TaskbarEntry>>>,taskbar_actions:Receiver<taskbar_widget::TaskbarAction>)->Self{
        let (ui_tx,ui_rx)=mpsc::channel();
        let initial=enumerate_hid_candidates().unwrap_or_default();
        let known_paths=initial.iter().map(|candidate|candidate.path.clone()).collect();
        let initial_count=initial.len();
        let mut app=Self{config,path,page:AppPage::Overview,connection_mode:ConnectionMode::Usb,
            candidates:initial,selected:0,kind:0,label:String::new(),
            channel_checking:false,channel_check_result:None,pending_remove:None,
            ble_candidates:Vec::new(),selected_ble:0,ble_scanning:false,known_paths,last_auto_scan:Instant::now(),
            newly_detected:Vec::new(),last_detected_count:initial_count,last_scan_at:None,
            known_percent:"80".into(),byte_candidates:Vec::new(),selected_byte:0,pending:None,status:"Готово".into(),scanning:false,
            battery_rx,battery_tx,ui_rx,ui_tx,monitor_started:HashSet::new(),taskbar_snapshot,taskbar_actions,exiting:false,window_hidden:false};
        for device in app.config.devices.clone(){app.start_device_monitor(device);}app
    }
    fn start_device_monitor(&mut self,device:SavedDevice){
        if self.monitor_started.insert(device.id.clone()){
            let result=match device.transport {
                DeviceTransport::Hid=>start_monitor(device,self.battery_tx.clone()),
                DeviceTransport::BluetoothLe=>start_ble_monitor(device,self.battery_tx.clone()),
            };
            if let Err(e)=result{self.status=format!("Ошибка запуска мониторинга: {e:#}");}
        }
    }
    fn play_sound(&self){if self.config.sound_enabled{play_notification_sound(self.config.sound_path.as_deref());}}
    fn scan_bluetooth(&mut self){
        if self.ble_scanning{return;}
        self.ble_scanning=true;self.status="Поиск Bluetooth LE-устройств…".into();
        let tx=self.ui_tx.clone();
        thread::spawn(move||{let result=scan_ble_candidates().map_err(|error|format!("{error:#}"));let _=tx.send(UiMessage::BleCandidates(result));});
    }
    fn add_ble_device(&mut self){
        let Some(candidate)=self.ble_candidates.get(self.selected_ble).cloned()else{self.status="Сначала выбери Bluetooth LE-устройство".into();return;};
        if self.config.devices.iter().any(|device|device.path.eq_ignore_ascii_case(&candidate.address)){
            self.status="Это Bluetooth-устройство уже добавлено".into();return;
        }
        let name=candidate.name.to_lowercase();
        let kind=if name.contains("head")||name.contains("buds")||name.contains("ear")||name.contains("sound")||name.contains("zone"){DeviceKind::Headset}else{DeviceKind::Other};
        let device=SavedDevice{id:format!("ble-{}",candidate.address.replace(':',"")),label:candidate.name,kind,
            path:candidate.address,vendor_id:0,product_id:0,transport:DeviceTransport::BluetoothLe,
            report_kind:ReportKind::Feature,report_id:None,report_length:1,byte_offset:0,input_has_report_ids:false,battery:None,connected:false};
        self.config.devices.push(device.clone());self.save();self.start_device_monitor(device);self.play_sound();
        self.status="Bluetooth LE-устройство добавлено. Ожидаю стандартный Battery Service (2A19)…".into();
    }
    fn save(&mut self){if let Err(e)=save_config(&self.path,&self.config){self.status=format!("Не удалось сохранить настройки: {e:#}");}}
    fn refresh_devices(&mut self){
        self.status="Поиск HID-интерфейсов…".into();let tx=self.ui_tx.clone();
        thread::spawn(move||{let result=enumerate_hid_candidates().map_err(|e|format!("{e:#}"));let _=tx.send(UiMessage::Candidates(result));});
    }
    fn begin_channel_check(&mut self) {
        let Some(candidate) = self.candidates.get(self.selected).cloned() else {
            self.status = "Сначала найди HID-интерфейсы приёмника.".into();
            return;
        };
        self.channel_checking = true;
        self.channel_check_result = None;
        self.status = "Проверка HID-канала связи: перемести мышь или нажми кнопку устройства.".into();
        let sender = self.ui_tx.clone();
        thread::spawn(move || {
            let result = check_hid_channel(&candidate)
                .map(|report| channel_check_summary(&candidate, &report))
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(UiMessage::ChannelCheck(result));
        });
    }

    fn begin_scan(&mut self){
        let Some(candidate)=self.candidates.get(self.selected).cloned()else{self.status="Сначала найди HID-интерфейсы".into();return;};
        let percent=match self.known_percent.trim().parse::<u8>(){Ok(x) if x<=100=>x,_=>{self.status="Введи заряд от 0 до 100".into();return;}};
        if self.config.devices.iter().any(|d|d.path==candidate.path){self.status="Этот интерфейс уже добавлен".into();return;}
        self.scanning=true;self.byte_candidates.clear();self.status="Сканирование 30 секунд: выключи и снова включи устройство…".into();
        let tx=self.ui_tx.clone();thread::spawn(move||{
            let result=capture_reports(&candidate);
            let wrapped=match result{
                Ok((layout,frames))=>ScanResult{selected:candidate,current_percent:percent,layout,frames,error:None},
                Err(e)=>ScanResult{selected:candidate,current_percent:percent,layout:ReportLayout::default(),frames:Vec::new(),error:Some(format!("{e:#}"))},
            };let _=tx.send(UiMessage::Scan(wrapped));
        });
    }
    fn finish_scan(&mut self,result:ScanResult){
        self.scanning=false;if let Some(e)=result.error{self.status=format!("Ошибка сканирования: {e}");return;}
        self.byte_candidates=find_matching_bytes(&result.frames,result.current_percent);
        if self.byte_candidates.is_empty(){self.status="Устойчивое поле заряда не найдено. Возможно, устройство использует фирменный протокол или Bluetooth GATT.".into();return;}
        self.pending=Some((result.selected.clone(),result.layout.has_report_ids));
        self.label=if result.selected.product_name.is_empty(){"Устройство".into()}else{result.selected.product_name};
        self.known_percent=result.current_percent.to_string();self.selected_byte=0;
        self.status="Выбери поле, затем нажми «Сохранить устройство».".into();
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
                                };
                                ui.label(format!("{kind} · {transport}"));
                                if device.transport == DeviceTransport::Hid {
                                    ui.label(format!("VID {:04X} · PID {:04X}", device.vendor_id, device.product_id));
                                }
                                ui.label(if device.battery.is_some() {
                                    "Получено значение заряда"
                                } else {
                                    "Ожидание данных о батарее"
                                });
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
        section_intro(ui, "Подключение", "Выбери способ связи и следуй шагам мастера.");

        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.connection_mode, ConnectionMode::Usb, "USB / 2,4 ГГц");
            ui.selectable_value(&mut self.connection_mode, ConnectionMode::BluetoothLe, "Bluetooth LE");
        });
        ui.separator();

        match self.connection_mode {
            ConnectionMode::Usb => {
                ui.heading("Шаг 1. Найти приёмник");
                ui.label("Подключи USB-ресивер. Выбери его интерфейс из списка ниже.");
                ui.horizontal(|ui| {
                    if primary_action(ui, "Найти HID-интерфейсы", !self.scanning && !self.channel_checking).clicked() {
                        self.refresh_devices();
                    }
                    ui.label(format!("Найдено: {}", self.candidates.len()));
                    if self.channel_checking { ui.spinner(); }
                });

                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("РЕЗУЛЬТАТ ПОИСКА").small().strong()
                                .color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                            ui.heading(format!("{} интерфейсов", self.last_detected_count));
                            ui.label(format!("В списке профилей: {}", self.config.devices.len()));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.vertical(|ui| {
                                ui.label("Новые интерфейсы");
                                ui.heading(self.newly_detected.len().to_string());
                                ui.label("с последнего поиска");
                            });
                        });
                    });
                    if let Some(last_scan) = self.last_scan_at {
                        ui.label(format!("Последнее обновление: {} сек. назад", last_scan.elapsed().as_secs()));
                    } else {
                        ui.label("Ожидание первого обновления списка.");
                    }
                    if !self.newly_detected.is_empty() {
                        ui.separator();
                        ui.strong("Что добавилось");
                        for candidate in self.newly_detected.iter().take(6) {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("НОВОЕ").small().strong()
                                    .color(ui.visuals().selection.stroke.color));
                                ui.label(&candidate.product_name);
                                ui.label(format!("{:04X}:{:04X}", candidate.vendor_id, candidate.product_id));
                                ui.label(format!("Usage {:04X}:{:04X}", candidate.usage_page, candidate.usage));
                            });
                        }
                        if self.newly_detected.len() > 6 {
                            ui.label(format!("И ещё {} интерфейсов…", self.newly_detected.len() - 6));
                        }
                    } else if self.last_scan_at.is_some() {
                        ui.label("Новых интерфейсов с прошлого поиска нет.");
                    }
                });

                let selected_name = self.candidates.get(self.selected)
                    .map(|candidate| format!("{} · {:04X}:{:04X}", candidate.product_name, candidate.vendor_id, candidate.product_id))
                    .unwrap_or_else(|| "Интерфейс не выбран".to_owned());
                egui::ComboBox::from_id_salt("receiver-interface")
                    .selected_text(selected_name)
                    .width(ui.available_width().min(430.0))
                    .show_ui(ui, |ui| {
                        for (index, candidate) in self.candidates.iter().enumerate() {
                            ui.selectable_value(&mut self.selected, index,
                                format!("{} · {:04X}:{:04X} · usage {:04X}:{:04X}",
                                    candidate.product_name, candidate.vendor_id, candidate.product_id,
                                    candidate.usage_page, candidate.usage));
                        }
                    });

                ui.add_space(10.0);
                ui.heading("Шаг 2. Проверить канал связи");
                ui.label("Проверка откроет HID-интерфейс и попробует получить отчёты. Ничего не записывает в устройство.");
                ui.label("Во время проверки перемести мышь или нажми кнопку гарнитуры.");
                ui.horizontal(|ui| {
                    if primary_action(ui, "Проверить канал связи", !self.channel_checking && !self.scanning && self.candidates.get(self.selected).is_some()).clicked() {
                        self.begin_channel_check();
                    }
                    if self.channel_checking {
                        ui.spinner();
                        ui.label("Проверяю 5 секунд…");
                    }
                });
                if let Some(result) = &self.channel_check_result {
                    ui.group(|ui| {
                        ui.strong("Результат проверки");
                        ui.label(result);
                    });
                }

                ui.add_space(10.0);
                ui.heading("Шаг 3. Найти показатель заряда");
                ui.horizontal(|ui| {
                    ui.label("Текущий заряд, известный тебе:");
                    ui.add(egui::TextEdit::singleline(&mut self.known_percent).desired_width(52.0));
                    ui.label("%");
                });
                ui.label("Укажи реальный процент заряда устройства. Во время сканирования выключи и снова включи его.");
                ui.horizontal(|ui| {
                    if primary_action(ui, "Сканировать заряд · 30 секунд", !self.scanning && !self.channel_checking && self.candidates.get(self.selected).is_some()).clicked() {
                        self.begin_scan();
                    }
                    if self.scanning {
                        ui.spinner();
                        ui.label("Сбор HID-отчётов…");
                    }
                });

                if !self.byte_candidates.is_empty() {
                    ui.separator();
                    ui.heading("Найденные поля");
                    ui.label("Это кандидаты, а не подтверждённые значения батареи. После добавления проверь изменение при зарядке и разрядке.");
                    egui::ComboBox::from_id_salt("battery-field")
                        .selected_text({
                            let candidate = &self.byte_candidates[self.selected_byte.min(self.byte_candidates.len() - 1)];
                            format!("{:?} · report {:?} · byte {}", candidate.kind, candidate.report_id, candidate.offset)
                        })
                        .show_ui(ui, |ui| {
                            for (index, candidate) in self.byte_candidates.iter().enumerate() {
                                ui.selectable_value(&mut self.selected_byte, index,
                                    format!("{:?} · report {:?} · byte {} · совпадений {}",
                                        candidate.kind, candidate.report_id, candidate.offset, candidate.hits));
                            }
                        });
                    ui.horizontal(|ui| {
                        ui.label("Название");
                        ui.add(egui::TextEdit::singleline(&mut self.label).desired_width(210.0));
                        ui.label("Тип");
                        egui::ComboBox::from_id_salt("device-kind")
                            .selected_text(["Мышь", "Гарнитура", "Другое"][self.kind])
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.kind, 0, "Мышь");
                                ui.selectable_value(&mut self.kind, 1, "Гарнитура");
                                ui.selectable_value(&mut self.kind, 2, "Другое");
                            });
                    });
                    if primary_action(ui, "Сохранить устройство", true).clicked() {
                        if let Some((candidate, has_ids)) = self.pending.clone() {
                            let selected = self.byte_candidates[self.selected_byte.min(self.byte_candidates.len() - 1)].clone();
                            let name = if self.label.trim().is_empty() {
                                candidate.product_name.clone()
                            } else {
                                self.label.trim().to_owned()
                            };
                            let device = SavedDevice {
                                id: format!("{:04x}{:04x}-{}", candidate.vendor_id, candidate.product_id, self.config.devices.len() + 1),
                                label: name,
                                kind: match self.kind {
                                    0 => DeviceKind::Mouse,
                                    1 => DeviceKind::Headset,
                                    _ => DeviceKind::Other,
                                },
                                path: candidate.path,
                                vendor_id: candidate.vendor_id,
                                product_id: candidate.product_id,
                                transport: DeviceTransport::Hid,
                                report_kind: selected.kind,
                                report_id: selected.report_id,
                                report_length: selected.report_length,
                                byte_offset: selected.offset,
                                input_has_report_ids: has_ids,
                                battery: None,
                                connected: false,
                            };
                            self.config.devices.push(device.clone());
                            self.save();
                            self.start_device_monitor(device);
                            self.play_sound();
                            self.byte_candidates.clear();
                            self.pending = None;
                            self.status = "Устройство сохранено. Проверяй, что заряд меняется корректно.".into();
                            self.page = AppPage::Devices;
                        }
                    }
                }
            }
            ConnectionMode::BluetoothLe => {
                ui.heading("Bluetooth LE");
                ui.label("Поиск устройств Bluetooth Low Energy. Поддерживается стандартная характеристика Battery Service (2A19).");
                ui.label("Обычный Bluetooth Classic и фирменные GATT-протоколы могут не поддерживаться.");
                ui.horizontal(|ui| {
                    if primary_action(ui, "Найти Bluetooth LE-устройства", !self.ble_scanning).clicked() {
                        self.scan_bluetooth();
                    }
                    if self.ble_scanning { ui.spinner(); }
                    ui.label(format!("Найдено: {}", self.ble_candidates.len()));
                });
                if !self.ble_candidates.is_empty() {
                    egui::ComboBox::from_id_salt("ble-device")
                        .selected_text(self.ble_candidates.get(self.selected_ble)
                            .map(|device| format!("{} · {}", device.name, device.address))
                            .unwrap_or_else(|| "Устройство не выбрано".to_owned()))
                        .width(ui.available_width().min(450.0))
                        .show_ui(ui, |ui| {
                            for (index, device) in self.ble_candidates.iter().enumerate() {
                                ui.selectable_value(&mut self.selected_ble, index,
                                    format!("{} · {}", device.name, device.address));
                            }
                        });
                    if primary_action(ui, "Добавить выбранное устройство", true).clicked() {
                        self.add_ble_device();
                    }
                }
            }
        }

        ui.add_space(16.0);
        ui.separator();
        ui.label(egui::RichText::new(&self.status).color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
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
            ui.label("HID-отчёты открываются только для чтения. Приложение не отправляет HID Output Reports.");
            ui.label("Пользовательские настройки хранятся локально в профиле Windows.");
        });
    }
}

impl eframe::App for HubApp {
    fn ui(&mut self, ui_root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui_root.ctx().clone();

        while let Ok(update) = self.battery_rx.try_recv() {
            if let Some(device) = self.config.devices.iter_mut().find(|device| device.id == update.id) {
                device.battery = Some(update.percent);
                device.connected = true;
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
                UiMessage::Scan(result) => self.finish_scan(result),
                UiMessage::ChannelCheck(result) => {
                    self.channel_checking = false;
                    match result {
                        Ok(summary) => {
                            self.channel_check_result = Some(summary.clone());
                            self.status = "Проверка канала связи завершена.".into();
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
                    ui.label(egui::RichText::new("v0.4.0").small().color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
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
            ui.label(if self.scanning {
                "Сканирование заряда…"
            } else if self.channel_checking {
                "Проверка канала…"
            } else if self.ble_scanning {
                "Поиск Bluetooth LE…"
            } else {
                "Ожидание"
            });
        });

        egui::Panel::bottom("app-status").show(ui_root, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&self.status).color(ui.visuals().weak_text_color.unwrap_or(ui.visuals().text_color())));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new("HID · только чтение").small()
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

fn main()->eframe::Result<()>{
    let path=config_path().expect("Не удалось создать каталог настроек");
    let config=load_config(&path).unwrap_or_default();
    if config.autostart{let _=set_autostart(true);}
    let (tx,rx)=mpsc::channel();
    let (taskbar_snapshot,taskbar_actions)=taskbar_widget::launch();
    let options=eframe::NativeOptions{viewport:egui::ViewportBuilder::default().with_inner_size([980.0,740.0])
        .with_min_inner_size([760.0,600.0]).with_title(APP_NAME),..Default::default()};
    eframe::run_native(APP_NAME,options,Box::new(move|cc|{
        apply_ui_theme(&cc.egui_ctx);
        Ok(Box::new(HubApp::new(config,path,rx,tx,taskbar_snapshot,taskbar_actions)))
    }))
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn filters_standard_keyboard_mouse(){assert!(is_standard_pointer_or_keyboard(1,2));assert!(is_standard_pointer_or_keyboard(7,6));assert!(!is_standard_pointer_or_keyboard(0xff00,1));}
    #[test]fn detects_new_hid_interfaces_by_path(){
        let existing=HashSet::from(["old-path".to_owned()]);
        let candidates=vec![
            HidCandidate{path:"old-path".into(),product_name:"Known".into(),manufacturer:"".into(),vendor_id:1,product_id:2,usage_page:1,usage:1},
            HidCandidate{path:"new-path".into(),product_name:"New".into(),manufacturer:"".into(),vendor_id:3,product_id:4,usage_page:0xff00,usage:1},
        ];
        let added:Vec<_>=candidates.iter().filter(|item|!existing.contains(&item.path)).collect();
        assert_eq!(added.len(),1);
        assert_eq!(added[0].product_name,"New");
    }
    #[test]fn parses_input_and_feature_reports(){
        let d=[0x05,0x01,0x09,0x02,0xA1,0x01,0x85,0x04,0x75,0x08,0x95,0x02,0x81,0x02,0x75,0x08,0x95,0x04,0xB1,0x02,0xC0];
        let l=parse_report_descriptor(&d);assert_eq!(l.input_reports.len(),1);assert_eq!(l.feature_reports.len(),1);
    }
    #[test]fn calibration_never_invents_a_charge(){
        let f=vec![CapturedReport{kind:ReportKind::Input,report_id:Some(4),data:vec![55]},CapturedReport{kind:ReportKind::Input,report_id:Some(4),data:vec![56]},CapturedReport{kind:ReportKind::Input,report_id:Some(4),data:vec![54]}];
        assert!(find_matching_bytes(&f,86).is_empty());
    }
}
