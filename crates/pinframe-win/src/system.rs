//! M5 系统集成：全局热键、托盘/通知、开机自启、单实例、控制台接管。
//!
//! 全部走 `windows-sys 0.52`（§7.1）；不做键盘钩子，不写敏感注册表。

use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pinframe_platform::{
    Autostart, HotkeyId, HotkeyManager, KeyCode, KeyCombo, MenuItem, Notifier, PlatformError,
    Result, SingleInstance, Tray,
};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GENERIC_WRITE, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, POINT,
    RECT, WPARAM,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, ReleaseMutex, SetProcessWorkingSetSize,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIM_ADD, NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
    GetMessageW, IDI_APPLICATION, LoadIconW, MF_STRING, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
    RegisterClassW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetForegroundWindow, TPM_LEFTALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_COMMAND, WM_CONTEXTMENU,
    WM_HOTKEY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_USER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

const HOTKEY_TEMP_ID: u32 = 0x7FFF;
const TRAY_CALLBACK: u32 = WM_USER + 1;
// NOTIFYICON_VERSION_4 的鼠标事件码；Windows 11 的托盘溢出面板会走这一套。
const NIN_SELECT: u32 = WM_USER;
const NIN_KEYSELECT: u32 = WM_USER + 1;
const WM_COPYDATA: u32 = 0x004A;
const SINGLETON_TITLE: &str = "Pinframe.SingletonIPC";
const TRAY_CLASS: &str = "Pinframe.TrayWindow";

/// 托盘图标优先用 exe 里嵌的资源图标（winresource 写入 ID 1），
/// 这样换 `assets/icons/app.ico` 后托盘也同步，不会退回系统默认图标。
unsafe fn app_icon() -> isize {
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    if module != 0 {
        // MAKEINTRESOURCEW(1)：资源 ID 以小整数指针形式传入。
        let icon = unsafe { LoadIconW(module, std::ptr::without_provenance::<u16>(1)) };
        if icon != 0 {
            return icon;
        }
    }
    unsafe { LoadIconW(0, IDI_APPLICATION) }
}
const SINGLE_CLASS: &str = "Pinframe.SingletonWindow";

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn to_u16_slice(value: &str, out: &mut [u16]) {
    for (slot, unit) in out.iter_mut().zip(value.encode_utf16()) {
        *slot = unit;
    }
    if let Some(last) = out.last_mut() {
        *last = 0;
    }
}

// ── 全局热键 ─────────────────────────────────────────────────────────────

enum HotkeyMessage {
    Register(HotkeyId, KeyCombo, Sender<Result<()>>),
    UnregisterAll,
    Stop,
}

/// `RegisterHotKey` 绑定调用线程的消息队列，因此注册与消息循环都在同一个工作线程。
pub struct WinHotkeys {
    tx: Sender<HotkeyMessage>,
    worker: Option<JoinHandle<()>>,
}

impl WinHotkeys {
    pub fn new(sink: Arc<dyn Fn(HotkeyId) + Send + Sync>) -> Self {
        let (tx, rx) = channel();
        let worker = thread::Builder::new()
            .name("pinframe-hotkey".into())
            .spawn(move || {
                let mut registered: Vec<u32> = Vec::new();
                loop {
                    match rx.try_recv() {
                        Ok(HotkeyMessage::Register(id, combo, ack)) => {
                            let (flags, vk) = combo_to_vk(&combo);
                            let ok = unsafe { RegisterHotKey(0, id.0 as i32, flags, vk) };
                            let result = if ok == 0 {
                                let code = unsafe { GetLastError() };
                                Err(PlatformError::win32("注册全局热键", code))
                            } else {
                                registered.push(id.0);
                                Ok(())
                            };
                            let _ = ack.send(result);
                        }
                        Ok(HotkeyMessage::UnregisterAll) => {
                            for id in registered.drain(..) {
                                unsafe { UnregisterHotKey(0, id as i32) };
                            }
                        }
                        Ok(HotkeyMessage::Stop) => break,
                        Err(_) => {}
                    }
                    let mut message = MSG {
                        hwnd: 0,
                        message: 0,
                        wParam: 0,
                        lParam: 0,
                        time: 0,
                        pt: POINT { x: 0, y: 0 },
                    };
                    while unsafe { PeekMessageW(&mut message, 0, 0, 0, PM_REMOVE) } != 0 {
                        if message.message == WM_HOTKEY {
                            sink(HotkeyId(message.wParam as u32));
                        }
                        unsafe {
                            TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                for id in registered {
                    unsafe { UnregisterHotKey(0, id as i32) };
                }
            });
        Self {
            tx,
            worker: worker.ok(),
        }
    }
}

impl Drop for WinHotkeys {
    fn drop(&mut self) {
        let _ = self.tx.send(HotkeyMessage::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl HotkeyManager for WinHotkeys {
    fn register(&mut self, id: HotkeyId, combo: KeyCombo) -> Result<()> {
        let (ack_tx, ack_rx) = channel();
        self.tx
            .send(HotkeyMessage::Register(id, combo, ack_tx))
            .map_err(|_| PlatformError::Os("热键线程已退出".into()))?;
        ack_rx
            .recv()
            .map_err(|_| PlatformError::Os("热键线程无响应".into()))?
    }

    fn unregister_all(&mut self) {
        let _ = self.tx.send(HotkeyMessage::UnregisterAll);
    }

    fn probe_conflict(&self, combo: KeyCombo) -> Result<Option<String>> {
        let (flags, vk) = combo_to_vk(&combo);
        let ok = unsafe { RegisterHotKey(0, HOTKEY_TEMP_ID as i32, flags, vk) };
        if ok != 0 {
            unsafe { UnregisterHotKey(0, HOTKEY_TEMP_ID as i32) };
            return Ok(None);
        }
        let code = unsafe { GetLastError() };
        if code == 1409 {
            Ok(Some(format!("{} 已被其他程序占用", combo_label(&combo))))
        } else {
            Ok(Some(format!("注册失败（Win32 错误码 {code}）")))
        }
    }
}

fn combo_to_vk(combo: &KeyCombo) -> (u32, u32) {
    const MOD_ALT: u32 = 0x0001;
    const MOD_CONTROL: u32 = 0x0002;
    const MOD_SHIFT: u32 = 0x0004;
    const MOD_WIN: u32 = 0x0008;
    let mut flags = 0u32;
    if combo.alt {
        flags |= MOD_ALT;
    }
    if combo.ctrl {
        flags |= MOD_CONTROL;
    }
    if combo.shift {
        flags |= MOD_SHIFT;
    }
    if combo.meta {
        flags |= MOD_WIN;
    }
    let vk = match combo.key {
        // VK_F1 = 0x70，F(n) = 0x70 + (n - 1)；之前少减 1，导致 F1 注册成 F2。
        KeyCode::Function(number) => 0x70 + u32::from(number.saturating_sub(1)),
        KeyCode::Character(ch) => ch.to_ascii_uppercase() as u32,
        KeyCode::Escape => 0x1B,
        KeyCode::Enter => 0x0D,
        KeyCode::Space => 0x20,
        KeyCode::Tab => 0x09,
    };
    (flags, vk)
}

fn combo_label(combo: &KeyCombo) -> String {
    let mut parts = Vec::new();
    if combo.ctrl {
        parts.push("Ctrl");
    }
    if combo.alt {
        parts.push("Alt");
    }
    if combo.shift {
        parts.push("Shift");
    }
    if combo.meta {
        parts.push("Win");
    }
    let key_label = match combo.key {
        KeyCode::Function(number) => format!("F{number}"),
        KeyCode::Character(ch) => ch.to_ascii_uppercase().to_string(),
        KeyCode::Escape => "Esc".to_owned(),
        KeyCode::Enter => "Enter".to_owned(),
        KeyCode::Space => "Space".to_owned(),
        KeyCode::Tab => "Tab".to_owned(),
    };
    parts.push(&key_label);
    parts.join("+")
}

// ── 开机自启 ─────────────────────────────────────────────────────────────

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "Pinframe";

pub struct WinAutostart;

impl Autostart for WinAutostart {
    fn enable(&self) -> Result<()> {
        let exe = std::env::current_exe().map_err(|err| PlatformError::Os(err.to_string()))?;
        let command = format!("\"{}\"", exe.display());
        let name = wide(RUN_VALUE);
        let value = wide(&command);
        open_run_key(KEY_WRITE).and_then(|key| {
            let ok = unsafe {
                RegSetValueExW(
                    key,
                    name.as_ptr(),
                    0,
                    1, // REG_SZ
                    value.as_ptr() as *const u8,
                    (value.len() * 2) as u32,
                )
            };
            unsafe { RegCloseKey(key) };
            if ok == 0 {
                Ok(())
            } else {
                Err(PlatformError::win32("写开机自启", unsafe {
                    GetLastError()
                }))
            }
        })
    }

    fn disable(&self) -> Result<()> {
        let name = wide(RUN_VALUE);
        open_run_key(KEY_WRITE).and_then(|key| {
            let ok = unsafe { RegDeleteValueW(key, name.as_ptr()) };
            unsafe { RegCloseKey(key) };
            if ok == 0 || unsafe { GetLastError() } == 2 {
                Ok(())
            } else {
                Err(PlatformError::win32("删除开机自启", unsafe {
                    GetLastError()
                }))
            }
        })
    }

    fn is_enabled(&self) -> Result<bool> {
        let name = wide(RUN_VALUE);
        let Ok(key) = open_run_key(KEY_READ) else {
            return Ok(false);
        };
        let mut kind = 0u32;
        let mut size = 0u32;
        let result = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(key) };
        Ok(result == 0)
    }
}

fn open_run_key(access: u32) -> Result<HANDLE> {
    let key_path = wide(RUN_KEY);
    let mut key = 0isize;
    let result =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_path.as_ptr(), 0, access, &mut key) };
    if result == 0 {
        Ok(key)
    } else {
        Err(PlatformError::win32("打开自启注册表项", result))
    }
}

/// 截图/设置窗口关闭后把工作集还给系统。wgpu 与 D3D12 会保留较大的驱动分配，
/// 进程常驻时让 Windows 先回收不活跃页，任务管理器里的内存不会一直停在峰值。
pub fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

// ── 托盘与通知 ───────────────────────────────────────────────────────────

pub struct WinTray {
    hwnd: Arc<AtomicIsize>,
    menu: Arc<Mutex<Vec<MenuItem>>>,
}

impl WinTray {
    pub fn new(sink: Arc<dyn Fn(u32) + Send + Sync>) -> Self {
        let hwnd = Arc::new(AtomicIsize::new(0));
        let menu = Arc::new(Mutex::new(Vec::new()));
        let thread_hwnd = hwnd.clone();
        let thread_menu = menu.clone();
        let thread_sink = sink.clone();
        let _ = thread::Builder::new()
            .name("pinframe-tray".into())
            .spawn(move || {
                tray_thread(thread_hwnd, thread_menu, thread_sink);
            });
        // 热键冲突提示可能紧跟着 `WinTray::new` 发生；等窗口就绪，别让气泡丢掉。
        for _ in 0..50 {
            if hwnd.load(Ordering::Acquire) != 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        Self { hwnd, menu }
    }

    fn icon_data(&self) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd.load(Ordering::Relaxed) as HWND;
        data.uID = 1;
        data.uFlags = NIF_ICON | NIF_MESSAGE;
        data.uCallbackMessage = TRAY_CALLBACK;
        data.hIcon = unsafe { app_icon() };
        to_u16_slice("Pinframe", &mut data.szTip);
        data
    }
}

impl Tray for WinTray {
    fn set_menu(&self, items: Vec<MenuItem>) -> Result<()> {
        *self
            .menu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = items;
        Ok(())
    }
}

impl Notifier for WinTray {
    fn notify(&self, title: &str, body: &str) -> Result<()> {
        let mut data = self.icon_data();
        data.uFlags |= NIF_INFO;
        to_u16_slice(title, &mut data.szInfoTitle);
        to_u16_slice(body, &mut data.szInfo);
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        if ok == 0 {
            Err(PlatformError::win32("写托盘通知", unsafe {
                GetLastError()
            }))
        } else {
            Ok(())
        }
    }
}

fn tray_thread(
    hwnd_slot: Arc<AtomicIsize>,
    menu: Arc<Mutex<Vec<MenuItem>>>,
    sink: Arc<dyn Fn(u32) + Send + Sync>,
) {
    unsafe {
        let class = wide(TRAY_CLASS);
        let window_class = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(tray_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: 0 as HINSTANCE,
            hIcon: 0,
            hCursor: 0,
            hbrBackground: 0,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&window_class);
        let name = wide(TRAY_CLASS);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            name.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            std::ptr::null(),
        );
        hwnd_slot.store(hwnd as isize, Ordering::Release);
        if hwnd != 0 {
            let mut data: NOTIFYICONDATAW = std::mem::zeroed();
            data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = 1;
            data.uFlags = NIF_ICON | NIF_MESSAGE;
            data.uCallbackMessage = TRAY_CALLBACK;
            data.hIcon = app_icon();
            to_u16_slice("Pinframe", &mut data.szTip);
            if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
                // 明确使用 V4 事件：左键是 NIN_SELECT，右键是 WM_CONTEXTMENU。
                // Windows 11 的托盘溢出窗口对 V4 的支持比 legacy WM_RBUTTONUP 稳定。
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                Shell_NotifyIconW(NIM_SETVERSION, &data);
            }
        }
        let mut message = MSG {
            hwnd: 0,
            message: 0,
            wParam: 0,
            lParam: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };
        while GetMessageW(&mut message, 0, 0, 0) > 0 {
            if message.message == WM_COMMAND {
                sink((message.wParam & 0xFFFF) as u32);
            } else if message.message == TRAY_CALLBACK {
                let low = (message.lParam & 0xFFFF) as u32;
                if low == WM_RBUTTONUP
                    || low == WM_CONTEXTMENU
                    || low == WM_LBUTTONUP
                    || low == NIN_SELECT
                    || low == NIN_KEYSELECT
                {
                    // 左右键都打开同一个菜单：托盘图标在 Windows 11 溢出区时，
                    // 右键事件可能被外壳吞掉；左键菜单保证“设置/退出”始终可达。
                    // 菜单里的“截图”仍然是一键入口。
                    let mut cursor = POINT { x: 0, y: 0 };
                    if GetCursorPos(&mut cursor) == 0 {
                        continue;
                    }
                    let popup = windows_sys::Win32::UI::WindowsAndMessaging::CreatePopupMenu();
                    for item in menu.lock().unwrap_or_else(|p| p.into_inner()).iter() {
                        let label = wide(&item.label);
                        windows_sys::Win32::UI::WindowsAndMessaging::AppendMenuW(
                            popup,
                            MF_STRING,
                            item.id as usize,
                            label.as_ptr(),
                        );
                    }
                    // 托盘菜单必须先拿到前台，否则 Windows 会在菜单弹出的同一瞬间
                    // 把它关掉（常见表现就是右键没反应）。TPM_RETURNCMD 直接返回
                    // 选中的命令，避免依赖弹出菜单消息的回传顺序。
                    SetForegroundWindow(hwnd);
                    let command = TrackPopupMenu(
                        popup,
                        TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
                        cursor.x,
                        cursor.y,
                        0,
                        hwnd,
                        std::ptr::null::<RECT>(),
                    );
                    let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
                    let _ = windows_sys::Win32::UI::WindowsAndMessaging::DestroyMenu(popup);
                    if command != 0 {
                        sink(command as u32);
                    }
                }
            }
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LPARAM {
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

// ── 单实例 ───────────────────────────────────────────────────────────────

const MUTEX_NAME: &str = "Local\\Pinframe.Singleton.{6E9B1C3D-4F21-4C7A-9E55-0B7F4A2D8C10}";

pub struct WinSingleInstance {
    mutex: AtomicIsize,
    sink: Arc<dyn Fn(Vec<String>) + Send + Sync>,
}

impl WinSingleInstance {
    pub fn new(sink: Arc<dyn Fn(Vec<String>) + Send + Sync>) -> Self {
        Self {
            mutex: AtomicIsize::new(0),
            sink,
        }
    }
}

impl SingleInstance for WinSingleInstance {
    fn acquire(&self) -> Result<bool> {
        let name = wide(MUTEX_NAME);
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle == 0 {
            return Err(PlatformError::win32("创建单实例互斥体", unsafe {
                GetLastError()
            }));
        }
        let last = unsafe { GetLastError() };
        self.mutex.store(handle as isize, Ordering::Release);
        if last == ERROR_ALREADY_EXISTS {
            return Ok(false);
        }
        let sink = self.sink.clone();
        let _ = thread::Builder::new()
            .name("pinframe-ipc".into())
            .spawn(move || ipc_thread(sink));
        Ok(true)
    }

    fn forward(&self, args: &[String]) -> Result<()> {
        let title = wide(SINGLETON_TITLE);
        let target = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
        if target == 0 {
            return Err(PlatformError::Os("找不到已有实例".into()));
        }
        let joined = args.join("\u{1f}");
        let bytes = wide(&joined);
        let mut data = CopyDataStruct {
            dw_data: 1,
            cb_data: (bytes.len() * 2) as u32,
            lp_data: bytes.as_ptr() as *const c_void,
        };
        let mut result = 0usize;
        let ok = unsafe {
            SendMessageTimeoutW(
                target,
                WM_COPYDATA,
                0,
                &mut data as *mut CopyDataStruct as LPARAM,
                SMTO_ABORTIFHUNG,
                1000,
                &mut result,
            )
        };
        if ok == 0 {
            Err(PlatformError::win32("转发命令行", unsafe {
                GetLastError()
            }))
        } else {
            Ok(())
        }
    }
}

impl Drop for WinSingleInstance {
    fn drop(&mut self) {
        let handle = self.mutex.swap(0, Ordering::AcqRel);
        if handle != 0 {
            unsafe {
                ReleaseMutex(handle as HANDLE);
            }
        }
    }
}

#[repr(C)]
struct CopyDataStruct {
    dw_data: usize,
    cb_data: u32,
    lp_data: *const c_void,
}

fn ipc_thread(sink: Arc<dyn Fn(Vec<String>) + Send + Sync>) {
    unsafe {
        let class = wide(SINGLE_CLASS);
        let window_class = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(ipc_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: 0 as HINSTANCE,
            hIcon: 0,
            hCursor: 0,
            hbrBackground: 0,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&window_class);
        let name = wide(SINGLETON_TITLE);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            name.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            std::ptr::null(),
        );
        let mut message = MSG {
            hwnd: 0,
            message: 0,
            wParam: 0,
            lParam: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };
        while GetMessageW(&mut message, 0, 0, 0) > 0 {
            if message.message == WM_COPYDATA {
                let data = &*(message.lParam as *const CopyDataStruct);
                let units = std::slice::from_raw_parts(
                    data.lp_data as *const u16,
                    data.cb_data as usize / 2,
                );
                let joined = String::from_utf16_lossy(units);
                sink(joined.split('\u{1f}').map(str::to_owned).collect());
            }
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn ipc_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LPARAM {
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

// ── 控制台接管（SYS-08） ────────────────────────────────────────────────

/// release 是 windows 子系统，CLI 的 `println!` 默认没有控制台。
/// 挂到父进程控制台并把三个标准句柄指向 `CONIN$` / `CONOUT$`。
pub fn attach_console() {
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let input = wide("CONIN$");
        let output = wide("CONOUT$");
        let handle = CreateFileW(
            input.as_ptr(),
            0x80000000,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        );
        if handle != -1isize as HANDLE {
            SetStdHandle(STD_INPUT_HANDLE, handle);
        }
        let handle = CreateFileW(
            output.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        );
        if handle != -1isize as HANDLE {
            SetStdHandle(STD_OUTPUT_HANDLE, handle);
            SetStdHandle(STD_ERROR_HANDLE, handle);
        }
        let _ = GetStdHandle(STD_OUTPUT_HANDLE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combo(ctrl: bool, shift: bool, key: KeyCode) -> KeyCombo {
        KeyCombo {
            ctrl,
            alt: false,
            shift,
            meta: false,
            key,
        }
    }

    #[test]
    fn function_keys_map_to_their_own_vk() {
        // VK_F1 = 0x70 … VK_F24 = 0x87；错一位会让 F1 变成 F2（历史 bug）。
        for number in 1..=24u8 {
            let (_, vk) = combo_to_vk(&combo(false, false, KeyCode::Function(number)));
            assert_eq!(
                vk,
                0x6F + u32::from(number),
                "F{number} 应映射到 VK 0x{:02X}",
                0x6F + u32::from(number)
            );
        }
    }

    #[test]
    fn modifiers_use_register_hotkey_flags() {
        let (flags, vk) = combo_to_vk(&combo(true, true, KeyCode::Function(3)));
        assert_eq!(flags, 0x0002 | 0x0004);
        assert_eq!(vk, 0x72, "Ctrl+Shift+F3 是 VK_F3");
    }

    #[test]
    fn labels_are_human_readable() {
        assert_eq!(
            combo_label(&combo(true, true, KeyCode::Function(1))),
            "Ctrl+Shift+F1"
        );
        assert_eq!(
            combo_label(&combo(false, false, KeyCode::Character('a'))),
            "A"
        );
    }
}
