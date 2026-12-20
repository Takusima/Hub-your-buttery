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
}
#[derive(Debug)]
struct ScanResult {
    selected: HidCandidate, current_percent: u8, layout: ReportLayout,
    frames: Vec<CapturedReport>, error: Option<String>,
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
    config:AppConfig,path:PathBuf,candidates:Vec<HidCandidate>,selected:usize,kind:usize,label:String,
    ble_candidates:Vec<BleCandidate>,selected_ble:usize,ble_scanning:bool,
    known_paths:HashSet<String>,last_auto_scan:Instant,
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
        let mut app=Self{config,path,candidates:initial,selected:0,kind:0,label:String::new(),
            ble_candidates:Vec::new(),selected_ble:0,ble_scanning:false,known_paths,last_auto_scan:Instant::now(),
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
impl eframe::App for HubApp{
    fn ui(&mut self, ui_root: &mut egui::Ui, _frame:&mut eframe::Frame){
        let ctx = ui_root.ctx().clone();
        let mut style=(*ctx.style_of(egui::Theme::Dark)).clone();
        style.visuals=egui::Visuals::dark();
        style.visuals.window_fill=egui::Color32::from_rgb(19,17,28);
        style.visuals.panel_fill=egui::Color32::from_rgb(20,18,30);
        style.visuals.widgets.noninteractive.bg_fill=egui::Color32::from_rgb(34,30,48);
        style.visuals.widgets.inactive.bg_fill=egui::Color32::from_rgb(44,37,62);
        style.visuals.widgets.hovered.bg_fill=egui::Color32::from_rgb(77,51,110);
        style.visuals.widgets.active.bg_fill=egui::Color32::from_rgb(111,73,157);
        style.visuals.selection.bg_fill=egui::Color32::from_rgb(112,72,165);
        style.visuals.override_text_color=Some(egui::Color32::from_rgb(237,230,248));
        ctx.set_style_of(egui::Theme::Dark, style);
        while let Ok(update)=self.battery_rx.try_recv(){if let Some(d)=self.config.devices.iter_mut().find(|d|d.id==update.id){d.battery=Some(update.percent);d.connected=true;}}
        while let Ok(action)=self.taskbar_actions.try_recv(){
            match action {
                taskbar_widget::TaskbarAction::OpenSettings=>{
                    self.window_hidden=false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                taskbar_widget::TaskbarAction::Exit=>{self.exiting=true;ctx.send_viewport_cmd(egui::ViewportCommand::Close);},
            }
        }
        if ctx.input(|input| input.viewport().close_requested()) && !self.exiting {
            self.window_hidden=true;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }
        if self.window_hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }
        while let Ok(message)=self.ui_rx.try_recv(){match message{
            UiMessage::Candidates(Ok(list))=>{self.candidates=list;self.selected=0;self.status=format!("Обнаружено HID-интерфейсов: {}",self.candidates.len());}
            UiMessage::Candidates(Err(e))=>self.status=format!("Ошибка поиска: {e}"),
            UiMessage::AutoDetected(Ok(list))=>{
                let current:HashSet<String>=list.iter().map(|candidate|candidate.path.clone()).collect();
                let new_count=list.iter().filter(|candidate|!self.known_paths.contains(&candidate.path)).count();
                if new_count>0{self.play_sound();self.status=format!("Обнаружено новых HID-интерфейсов: {new_count}");self.candidates=list.clone();self.selected=0;}
                self.known_paths=current;
            }
            UiMessage::AutoDetected(Err(_))=>{},
            UiMessage::BleCandidates(Ok(list))=>{self.ble_scanning=false;self.ble_candidates=list;self.selected_ble=0;self.status=format!("Найдено Bluetooth LE-устройств: {}",self.ble_candidates.len());}
            UiMessage::BleCandidates(Err(error))=>{self.ble_scanning=false;self.status=format!("Bluetooth LE: {error}");}
            UiMessage::Scan(result)=>self.finish_scan(result),
        }}
        if self.last_auto_scan.elapsed()>=Duration::from_secs(5){
            self.last_auto_scan=Instant::now();let tx=self.ui_tx.clone();
            thread::spawn(move||{let result=enumerate_hid_candidates().map_err(|error|format!("{error:#}"));let _=tx.send(UiMessage::AutoDetected(result));});
        }
        egui::Panel::top("header").show(ui_root,|ui|{
            ui.horizontal(|ui|{
                ui.heading(egui::RichText::new("HUB YOUR BUTTERY").size(24.0).strong().color(egui::Color32::from_rgb(195,153,255)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{ui.label(egui::RichText::new("WIRELESS BATTERY MANAGER").small().color(egui::Color32::from_rgb(158,137,184)));});
            });
        });
        egui::Panel::left("sidebar").resizable(false).default_size(190.0).show(ui_root,|ui|{
            ui.add_space(12.0);ui.label(egui::RichText::new("УПРАВЛЕНИЕ").small().strong().color(egui::Color32::GRAY));ui.separator();
            ui.label("▣  Устройства");ui.add_space(18.0);
            let mut autostart=self.config.autostart;
            if ui.checkbox(&mut autostart,"Запускать с Windows").changed(){
                match set_autostart(autostart){Ok(())=>{self.config.autostart=autostart;self.save();self.status=if autostart{"Автозапуск включён".into()}else{"Автозапуск выключен".into()};},Err(e)=>self.status=format!("Не удалось изменить автозапуск: {e:#}")}
            }
            ui.add_space(20.0);ui.label(egui::RichText::new("СТАТУС").small().strong().color(egui::Color32::GRAY));
            ui.label(format!("Устройств: {}",self.config.devices.len()));
            ui.label(if self.scanning{"Идёт сканирование"}else{"Ожидание"});
            ui.add_space(12.0);ui.label(egui::RichText::new("Чтение HID только для чтения").small().color(egui::Color32::GRAY));
        });
        egui::CentralPanel::default().show(ui_root,|ui|{
            ui.heading("Подключённые устройства");
            ui.add_space(8.0);
            ui.horizontal(|ui|{if ui.button("＋ Добавить устройство").clicked(){self.refresh_devices();}if ui.button("↻ Обновить").clicked(){self.refresh_devices();}});
            ui.add_space(10.0);
            if self.config.devices.is_empty(){ui.group(|ui|{ui.vertical_centered(|ui|{ui.add_space(24.0);ui.heading("Пока нет устройств");ui.label("Подключи USB-ресивер и добавь его интерфейс ниже.");ui.add_space(24.0);});});}
            let mut remove=None;
            for d in &self.config.devices{
                ui.group(|ui|{ui.horizontal(|ui|{
                    ui.label(match d.kind{DeviceKind::Mouse=>"🖱",DeviceKind::Headset=>"🎧",DeviceKind::Other=>"▣"});
                    ui.vertical(|ui|{ui.strong(&d.label);ui.label(format!("VID:{:04X} · PID:{:04X}",d.vendor_id,d.product_id));ui.label(if d.connected{"Подключено"}else{"Нет данных"});});
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                        ui.label(egui::RichText::new(d.battery.map(|p|format!("{p}%")).unwrap_or_else(||"—".into())).size(26.0).strong());
                        if ui.small_button("Удалить").clicked(){remove=Some(d.id.clone());}
                    });
                });});
            }
            if let Some(id)=remove{self.config.devices.retain(|d|d.id!=id);self.monitor_started.remove(&id);self.save();}
            ui.add_space(14.0);ui.separator();ui.heading("Добавление устройства");
            ui.horizontal(|ui|{if ui.button("Найти HID-интерфейсы").clicked(){self.refresh_devices();}ui.label(format!("Найдено: {}",self.candidates.len()));});
            egui::ComboBox::from_label("Интерфейс ресивера").selected_text(self.candidates.get(self.selected)
                .map(|c|format!("{} · {:04X}:{:04X}",c.product_name,c.vendor_id,c.product_id)).unwrap_or_else(||"Не выбран".into())).show_ui(ui,|ui|{
                for (i,c) in self.candidates.iter().enumerate(){ui.selectable_value(&mut self.selected,i,format!("{} · {:04X}:{:04X} · usage {:04X}:{:04X}",c.product_name,c.vendor_id,c.product_id,c.usage_page,c.usage));}
            });
            ui.horizontal(|ui|{ui.label("Имя");ui.text_edit_singleline(&mut self.label);ui.label("Тип");
                egui::ComboBox::from_id_salt("kind").selected_text(["Мышь","Наушники","Другое"][self.kind]).show_ui(ui,|ui|{
                    ui.selectable_value(&mut self.kind,0,"Мышь");ui.selectable_value(&mut self.kind,1,"Наушники");ui.selectable_value(&mut self.kind,2,"Другое");
                });
            });
            ui.horizontal(|ui|{ui.label("Известный заряд (%)");ui.add(egui::TextEdit::singleline(&mut self.known_percent).desired_width(55.0));
                if ui.add_enabled(!self.scanning,egui::Button::new("Сканировать 30 сек.")).clicked(){self.begin_scan();}
                if self.scanning{ui.spinner();}
            });
            if !self.byte_candidates.is_empty(){
                ui.separator();ui.label("Кандидаты поля заряда");
                egui::ComboBox::from_id_salt("byte").selected_text({
                    let c=&self.byte_candidates[self.selected_byte.min(self.byte_candidates.len()-1)];
                    format!("{:?} · report {:?} · byte {}",c.kind,c.report_id,c.offset)
                }).show_ui(ui,|ui|{for(i,c)in self.byte_candidates.iter().enumerate(){ui.selectable_value(&mut self.selected_byte,i,
                    format!("{:?} · report {:?} · byte {} · совпадений {}",c.kind,c.report_id,c.offset,c.hits));}});
                if ui.button("Сохранить устройство").clicked(){
                    if let Some((candidate,has_ids))=self.pending.clone(){
                        let c=self.byte_candidates[self.selected_byte.min(self.byte_candidates.len()-1)].clone();
                        let name=if self.label.trim().is_empty(){candidate.product_name.clone()}else{self.label.trim().to_owned()};
                        let device=SavedDevice{id:format!("{:04x}{:04x}-{}",candidate.vendor_id,candidate.product_id,self.config.devices.len()+1),
                            label:name,kind:match self.kind{0=>DeviceKind::Mouse,1=>DeviceKind::Headset,_=>DeviceKind::Other},
                            path:candidate.path,vendor_id:candidate.vendor_id,product_id:candidate.product_id,transport:DeviceTransport::Hid,
                            report_kind:c.kind,report_id:c.report_id,report_length:c.report_length,byte_offset:c.offset,input_has_report_ids:has_ids,battery:None,connected:false};
                        self.config.devices.push(device.clone());self.save();self.start_device_monitor(device);self.play_sound();
                        self.byte_candidates.clear();self.pending=None;self.status="Устройство сохранено".into();
                    }
                }
            }
            ui.add_space(16.0);
            ui.separator();
            ui.heading("Bluetooth LE");
            ui.horizontal(|ui|{
                if ui.add_enabled(!self.ble_scanning,egui::Button::new("Найти Bluetooth-устройства")).clicked(){self.scan_bluetooth();}
                if self.ble_scanning{ui.spinner();}
                ui.label(format!("Найдено: {}",self.ble_candidates.len()));
            });
            if !self.ble_candidates.is_empty(){
                egui::ComboBox::from_label("Bluetooth-устройство")
                    .selected_text(self.ble_candidates.get(self.selected_ble).map(|d|format!("{} · {}",d.name,d.address)).unwrap_or_else(||"Не выбрано".into()))
                    .show_ui(ui,|ui|{
                        for(index,device)in self.ble_candidates.iter().enumerate(){ui.selectable_value(&mut self.selected_ble,index,format!("{} · {}",device.name,device.address));}
                    });
                if ui.button("Добавить Bluetooth LE-устройство").clicked(){self.add_ble_device();}
            }
            ui.add_space(16.0);
            ui.separator();
            ui.heading("Звук подключений");
            if ui.checkbox(&mut self.config.sound_enabled,"Проигрывать звук при обнаружении нового устройства").changed(){self.save();}
            ui.horizontal(|ui|{
                if ui.button("Выбрать WAV…").clicked(){
                    if let Some(path)=rfd::FileDialog::new().add_filter("Звуки WAV",&["wav"]).pick_file(){
                        self.config.sound_path=Some(path.to_string_lossy().to_string());self.save();self.status="Звук уведомления выбран".into();
                    }
                }
                if ui.button("Тест звука").clicked(){play_notification_sound(self.config.sound_path.as_deref());}
                if ui.button("Системный звук").clicked(){self.config.sound_path=None;self.save();}
            });
            ui.label(self.config.sound_path.as_deref().unwrap_or("Используется системный звук Windows"));
            ui.add_space(10.0);ui.label(egui::RichText::new(&self.status).color(egui::Color32::from_rgb(190,158,235)));
        });
        if let Ok(mut snapshot)=self.taskbar_snapshot.lock(){
            *snapshot=self.config.devices.iter().map(|device|taskbar_widget::TaskbarEntry{
                kind:match device.kind{DeviceKind::Mouse=>0,DeviceKind::Headset=>1,DeviceKind::Other=>2},
                percent:device.battery,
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
    let options=eframe::NativeOptions{viewport:egui::ViewportBuilder::default().with_inner_size([900.0,720.0])
        .with_min_inner_size([720.0,560.0]).with_title(APP_NAME),..Default::default()};
    eframe::run_native(APP_NAME,options,Box::new(move|_cc|Ok(Box::new(HubApp::new(config,path,rx,tx,taskbar_snapshot,taskbar_actions)))))
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn filters_standard_keyboard_mouse(){assert!(is_standard_pointer_or_keyboard(1,2));assert!(is_standard_pointer_or_keyboard(7,6));assert!(!is_standard_pointer_or_keyboard(0xff00,1));}
    #[test]fn parses_input_and_feature_reports(){
        let d=[0x05,0x01,0x09,0x02,0xA1,0x01,0x85,0x04,0x75,0x08,0x95,0x02,0x81,0x02,0x75,0x08,0x95,0x04,0xB1,0x02,0xC0];
        let l=parse_report_descriptor(&d);assert_eq!(l.input_reports.len(),1);assert_eq!(l.feature_reports.len(),1);
    }
    #[test]fn calibration_never_invents_a_charge(){
        let f=vec![CapturedReport{kind:ReportKind::Input,report_id:Some(4),data:vec![55]},CapturedReport{kind:ReportKind::Input,report_id:Some(4),data:vec![56]},CapturedReport{kind:ReportKind::Input,report_id:Some(4),data:vec![54]}];
        assert!(find_matching_bytes(&f,86).is_empty());
    }
}
