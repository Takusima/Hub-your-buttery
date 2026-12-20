//! Small native child window placed immediately before the Windows notification area.
//! The taskbar owns it, so Windows does not put battery levels inside the hidden-icons flyout.
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock, mpsc::{self, Receiver, Sender}};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct TaskbarEntry {
    pub kind: u8,
    pub percent: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
pub enum TaskbarAction {
    OpenSettings,
    Exit,
}

type Hwnd = *mut c_void;
type Hdc = *mut c_void;
type Hmenu = *mut c_void;
type Hfont = *mut c_void;
type Hinstance = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point { x: i32, y: i32 }
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect { left: i32, top: i32, right: i32, bottom: i32 }
#[repr(C)]
struct PaintStruct {
    hdc: Hdc,
    erase: i32,
    paint: Rect,
    restore: i32,
    inc_update: i32,
    reserved: [u8; 32],
}
#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: Point,
}
type WndProc = Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>;
#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: WndProc,
    cls_extra: i32,
    wnd_extra: i32,
    instance: Hinstance,
    icon: Hwnd,
    cursor: Hwnd,
    background: Hwnd,
    menu_name: *const u16,
    class_name: *const u16,
}

static SNAPSHOT: OnceLock<Arc<Mutex<Vec<TaskbarEntry>>>> = OnceLock::new();
static ACTIONS: OnceLock<Sender<TaskbarAction>> = OnceLock::new();

pub fn launch() -> (Arc<Mutex<Vec<TaskbarEntry>>>, Receiver<TaskbarAction>) {
    let snapshot = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let _ = SNAPSHOT.set(snapshot.clone());
    let _ = ACTIONS.set(tx);
    let _ = thread::Builder::new().name("battery-taskbar-widget".into()).spawn(taskbar_thread);
    (snapshot, rx)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn taskbar_thread() {
    loop {
        unsafe {
            let instance = GetModuleHandleW(ptr::null());
            if instance.is_null() {
                thread::sleep(Duration::from_secs(2));
                continue;
            }
            let class_name = wide("HubYourButteryTaskbarWidget");
            let wc = WndClassW {
                style: 0x0002 | 0x0001, // CS_HREDRAW | CS_VREDRAW
                wnd_proc: Some(window_proc),
                cls_extra: 0,
                wnd_extra: 0,
                instance,
                icon: ptr::null_mut(),
                cursor: ptr::null_mut(),
                background: ptr::null_mut(),
                menu_name: ptr::null(),
                class_name: class_name.as_ptr(),
            };
            let _ = RegisterClassW(&wc);
            let taskbar_class = wide("Shell_TrayWnd");
            let taskbar = FindWindowW(taskbar_class.as_ptr(), ptr::null());
            if taskbar.is_null() {
                thread::sleep(Duration::from_secs(2));
                continue;
            }
            let title = wide("Hub your buttery battery levels");
            let hwnd = CreateWindowExW(
                0x00080000 | 0x00000080 | 0x08000000, // LAYERED | TOOLWINDOW | NOACTIVATE
                class_name.as_ptr(),
                title.as_ptr(),
                0x40000000 | 0x10000000, // WS_CHILD | WS_VISIBLE
                0, 0, 20, 32,
                taskbar,
                ptr::null_mut(),
                instance,
                ptr::null_mut(),
            );
            if hwnd.is_null() {
                thread::sleep(Duration::from_secs(3));
                continue;
            }
            let _ = SetLayeredWindowAttributes(hwnd, 0, 0, 0x00000001); // black color key
            let _ = SetTimer(hwnd, 1, 1200, ptr::null_mut());
            position_widget(hwnd, taskbar);

            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
        thread::sleep(Duration::from_secs(2));
    }
}

unsafe fn position_widget(hwnd: Hwnd, taskbar: Hwnd) {
    unsafe {
    let entries = SNAPSHOT.get().and_then(|s| s.lock().ok().map(|g| g.clone())).unwrap_or_default();
    if entries.is_empty() {
        let _ = ShowWindow(hwnd, 0);
        return;
    }
    let mut bar = Rect::default();
    if GetWindowRect(taskbar, &mut bar) == 0 { return; }
    let notify_class = wide("TrayNotifyWnd");
    let notify = FindWindowExW(taskbar, ptr::null_mut(), notify_class.as_ptr(), ptr::null());
    let mut notify_rect = Rect::default();
    let target_x = if !notify.is_null() && GetWindowRect(notify, &mut notify_rect) != 0 {
        notify_rect.left - bar.left
    } else {
        (bar.right - bar.left) - 190
    };
    let width = (entries.len() as i32 * 72 + 8).clamp(72, 420);
    let height = 34;
    let x = (target_x - width - 6).max(0);
    let y = ((bar.bottom - bar.top) - height) / 2;
    let _ = SetWindowPos(hwnd, ptr::null_mut(), x, y, width, height, 0x0010 | 0x0040 | 0x0004);
    let _ = ShowWindow(hwnd, 4); // SW_SHOWNOACTIVATE

    }
}

unsafe extern "system" fn window_proc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe {
    match msg {
        0x0014 => 1, // WM_ERASEBKGND: leave the layered color-key background transparent
        0x000F => {
            let mut ps: PaintStruct = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint_entries(hdc);
            let _ = EndPaint(hwnd, &ps);
            0
        }
        0x0113 => { // WM_TIMER
            let taskbar_class = wide("Shell_TrayWnd");
            let taskbar = FindWindowW(taskbar_class.as_ptr(), ptr::null());
            if !taskbar.is_null() {
                let _ = SetParent(hwnd, taskbar);
                position_widget(hwnd, taskbar);
            }
            let _ = InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        0x0201 => { // WM_LBUTTONDOWN
            send_action(TaskbarAction::OpenSettings);
            0
        }
        0x0205 => { // WM_RBUTTONUP
            show_context_menu(hwnd);
            0
        }
        0x0002 => { // WM_DESTROY
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }

    }
}

unsafe fn paint_entries(hdc: Hdc) {
    unsafe {
    let entries = SNAPSHOT.get().and_then(|s| s.lock().ok().map(|g| g.clone())).unwrap_or_default();
    let icon_face = wide("Segoe MDL2 Assets");
    let text_face = wide("Segoe UI");
    let icon_font: Hfont = CreateFontW(-17, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, icon_face.as_ptr());
    let text_font: Hfont = CreateFontW(-15, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, text_face.as_ptr());
    let old = SelectObject(hdc, icon_font);
    let _ = SetBkMode(hdc, 1); // TRANSPARENT
    for (index, entry) in entries.iter().enumerate() {
        let x = 7 + index as i32 * 72;
        let glyph = match entry.kind { 0 => 0xE962u16, 1 => 0xE7F6u16, _ => 0xE83Fu16 };
        let icon = [glyph];
        let _ = SetTextColor(hdc, 0x00D5B0FF); // soft purple
        let _ = TextOutW(hdc, x, 7, icon.as_ptr(), 1);
        let old_font = SelectObject(hdc, text_font);
        let value = entry.percent.map(|p| format!("{p}%")).unwrap_or_else(|| "—".to_owned());
        let color = match entry.percent {
            Some(p) if p <= 15 => 0x000000FF,
            Some(p) if p <= 30 => 0x0000A5FF,
            Some(_) => 0x00E8E2F2,
            None => 0x008C8C9C,
        };
        let _ = SetTextColor(hdc, color);
        let value: Vec<u16> = value.encode_utf16().collect();
        let _ = TextOutW(hdc, x + 22, 8, value.as_ptr(), value.len() as i32);
        let _ = SelectObject(hdc, old_font);
        let _ = SelectObject(hdc, icon_font);
    }
    let _ = SelectObject(hdc, old);
    let _ = DeleteObject(icon_font);
    let _ = DeleteObject(text_font);

    }
}

unsafe fn show_context_menu(hwnd: Hwnd) {
    unsafe {
    let menu: Hmenu = CreatePopupMenu();
    if menu.is_null() { return; }
    let settings = wide("Настройки");
    let exit = wide("Выход");
    let _ = AppendMenuW(menu, 0x0000, 1, settings.as_ptr());
    let _ = AppendMenuW(menu, 0x0800, 0, ptr::null()); // separator
    let _ = AppendMenuW(menu, 0x0000, 2, exit.as_ptr());
    let mut point = Point::default();
    let _ = GetCursorPos(&mut point);
    let _ = SetForegroundWindow(hwnd);
    let command = TrackPopupMenu(menu, 0x0100 | 0x0002, point.x, point.y, 0, hwnd, ptr::null());
    let _ = PostMessageW(hwnd, 0, 0, 0);
    let _ = DestroyMenu(menu);
    match command {
        1 => send_action(TaskbarAction::OpenSettings),
        2 => send_action(TaskbarAction::Exit),
        _ => {}
    }

    }
}

fn send_action(action: TaskbarAction) {
    if let Some(tx) = ACTIONS.get() { let _ = tx.send(action); }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> Hwnd;
    fn FindWindowExW(parent: Hwnd, child_after: Hwnd, class_name: *const u16, window_name: *const u16) -> Hwnd;
    fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn RegisterClassW(class: *const WndClassW) -> u16;
    fn CreateWindowExW(ex_style: u32, class_name: *const u16, window_name: *const u16, style: u32,
        x: i32, y: i32, width: i32, height: i32, parent: Hwnd, menu: Hmenu, instance: Hinstance, param: *mut c_void) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn SetTimer(hwnd: Hwnd, id: usize, interval: u32, callback: *mut c_void) -> usize;
    fn SetParent(hwnd: Hwnd, parent: Hwnd) -> Hwnd;
    fn SetWindowPos(hwnd: Hwnd, insert_after: Hwnd, x: i32, y: i32, width: i32, height: i32, flags: u32) -> i32;
    fn ShowWindow(hwnd: Hwnd, command: i32) -> i32;
    fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: i32) -> i32;
    fn BeginPaint(hwnd: Hwnd, ps: *mut PaintStruct) -> Hdc;
    fn EndPaint(hwnd: Hwnd, ps: *const PaintStruct) -> i32;
    fn SetLayeredWindowAttributes(hwnd: Hwnd, color_key: u32, alpha: u8, flags: u32) -> i32;
    fn CreatePopupMenu() -> Hmenu;
    fn AppendMenuW(menu: Hmenu, flags: u32, id: usize, text: *const u16) -> i32;
    fn TrackPopupMenu(menu: Hmenu, flags: u32, x: i32, y: i32, reserved: i32, hwnd: Hwnd, rect: *const Rect) -> usize;
    fn DestroyMenu(menu: Hmenu) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn PostQuitMessage(exit_code: i32);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(module_name: *const u16) -> Hinstance;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateFontW(height:i32,width:i32,escapement:i32,orientation:i32,weight:i32,italic:u32,underline:u32,strike_out:u32,
        char_set:u32,out_precision:u32,clip_precision:u32,quality:u32,pitch_and_family:u32,face_name:*const u16)->Hfont;
    fn SelectObject(hdc:Hdc, object:*mut c_void)->*mut c_void;
    fn DeleteObject(object:*mut c_void)->i32;
    fn SetBkMode(hdc:Hdc, mode:i32)->i32;
    fn SetTextColor(hdc:Hdc, color:u32)->u32;
    fn TextOutW(hdc:Hdc,x:i32,y:i32,text:*const u16,length:i32)->i32;
}
