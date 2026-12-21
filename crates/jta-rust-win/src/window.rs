//! 窗口平台特化（§7.3 `WindowExt`）。
//!
//! 这里集中所有 `WS_EX_*` / `SetWindowPos` / DWM / IME 细节；
//! `jta-rust-ui` 只通过 `raw-window-handle` 交出窗口，不写任何样式位。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use jta_rust_core::geom::PhysicalRect;
use jta_rust_platform::{PlatformError, Result, WindowExt};
use raw_window_handle::RawWindowHandle;
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT, RECT, TRUE};
use windows_sys::Win32::UI::Input::Ime::{
    CANDIDATEFORM, CFS_POINT, COMPOSITIONFORM, ImmGetContext, ImmSetCandidateWindow,
    ImmSetCompositionWindow,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongPtrW, GetWindowRect, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST,
    IsWindowVisible, SW_HIDE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOREDRAW, SWP_NOSIZE, SWP_NOZORDER, SetWindowDisplayAffinity,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WS_EX_APPWINDOW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};

const CFS_FORCE_POSITION: u32 = 0x20;

/// `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 能力缓存。
/// 0 = 未探测，1 = 可用（Win10 2004+ / Win11），2 = 不可用（旧 Win10 走回退隐藏）。
static WDA_EXCLUDE_STATE: AtomicU8 = AtomicU8::new(0);

impl WinWindow {
    /// 显示后把被 winit `set_visible(true)` 重写掉的扩展样式位补回来。
    ///
    /// winit 的 `Window::set_visible` 会用自身缓存的 `WindowFlags` 重算并覆盖
    /// `GWL_EXSTYLE`：其中带 `WS_EX_APPWINDOW`，但不含平台层写入的
    /// `WS_EX_TOOLWINDOW` / `WS_EX_NOACTIVATE`。不补的话，覆盖层与贴图每次显示
    /// 都会短暂出现在任务栏、点击贴图会抢走焦点（PIN-03）。
    ///
    /// 只写样式位，不调用 `SetWindowPos(SWP_FRAMECHANGED)`，避免整窗重算重绘。
    pub fn reapply_after_show(&self, no_activate: bool) {
        self.apply_skip_taskbar(true);
        if no_activate {
            self.apply_no_activate(true);
        }
    }

    fn apply_skip_taskbar(&self, on: bool) {
        let mut style = unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) } as u32;
        if on {
            style |= WS_EX_TOOLWINDOW;
            style &= !WS_EX_APPWINDOW;
        } else {
            style &= !WS_EX_TOOLWINDOW;
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style as isize);
        }
    }

    fn apply_no_activate(&self, on: bool) {
        let mut style = unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) } as u32;
        if on {
            style |= WS_EX_NOACTIVATE;
        } else {
            style &= !WS_EX_NOACTIVATE;
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style as isize);
        }
    }
}

/// 由 `raw-window-handle` 构造，绝不接收裸 `HWND`。
#[derive(Debug, Clone)]
pub struct WinWindow {
    hwnd: HWND,
    /// 仅在 `WDA_EXCLUDEFROMCAPTURE` 不可用时使用：记录是不是我们把它藏起来的，
    /// 恢复时不能把用户本来隐藏的窗口强行显示出来。
    hidden_for_capture: Arc<AtomicBool>,
}

impl WindowExt for WinWindow {
    fn attach(handle: RawWindowHandle) -> Result<Self> {
        match handle {
            RawWindowHandle::Win32(handle) => Ok(Self {
                hwnd: handle.hwnd.get() as HWND,
                hidden_for_capture: Arc::new(AtomicBool::new(false)),
            }),
            _ => Err(PlatformError::NotImplemented("非 Windows 窗口句柄")),
        }
    }

    fn set_click_through(&self, on: bool) {
        // 透明分层 + 穿透后必须 SWP_FRAMECHANGED，否则要等下一次样式变更才生效（§5.4）。
        let mut style = unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) } as u32;
        if on {
            style |= WS_EX_LAYERED | WS_EX_TRANSPARENT;
        } else {
            style &= !WS_EX_TRANSPARENT;
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style as isize);
            SetWindowPos(
                self.hwnd,
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    fn set_always_on_top(&self, on: bool) {
        unsafe {
            SetWindowPos(
                self.hwnd,
                if on { HWND_TOPMOST } else { HWND_NOTOPMOST },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    fn set_skip_taskbar(&self, on: bool) {
        // 只写位，不 SetWindowPos(SWP_FRAMECHANGED)：FRAMECHANGED 会触发整窗
        // 重算与重绘，显示/恢复时表现为一次闪屏。窗口显示后 winit 会重写
        // exstyle，届时由 `reapply_after_show` 补回。
        self.apply_skip_taskbar(on);
    }

    fn set_no_activate(&self, on: bool) {
        // PIN-03：贴图被点击时不抢走用户正在输入的窗口焦点。
        // 同 `set_skip_taskbar`，只写样式位，不触发 FRAMECHANGED 重绘。
        self.apply_no_activate(on);
    }

    fn raise(&self) {
        // 只在置顶层内部重排 z 序，不调用 SetForegroundWindow。
        // 用 HWND_TOP 而不是再次 HWND_TOPMOST：后者会重新声明置顶属性，
        // 透明分层窗口会因此整窗重组，表现为点击贴图时闪一下。
        // SWP_NOREDRAW 让 z 序调整只走 DWM 合成，不触发 WM_PAINT 重绘。
        unsafe {
            SetWindowPos(
                self.hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOREDRAW,
            );
        }
    }

    fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32) {
        // 单次 SetWindowPos 同步完成移动+改尺寸：分两次会留下「新位置旧尺寸」
        // 的中间帧；SWP_NOREDRAW 避免 GDI 失效重绘，调用方紧接着配置并 present。
        unsafe {
            SetWindowPos(
                self.hwnd,
                0,
                x,
                y,
                width.max(1) as i32,
                height.max(1) as i32,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOREDRAW,
            );
        }
    }

    fn set_cloaked(&self, on: bool) {
        // 用户显式隐藏/显示：真的从屏幕消失。抓到快照后由上层恢复。
        unsafe {
            ShowWindow(self.hwnd, if on { SW_HIDE } else { SW_SHOWNOACTIVATE });
        }
    }

    fn set_capture_hidden(&self, on: bool) {
        // `DWMWA_CLOAKED` 是**只读**属性：`DwmSetWindowAttribute(DWMWA_CLOAKED)`
        // 返回 E_INVALIDARG（实测 0x80070057），所以不能用它来 cloak。
        // 改用 `WDA_EXCLUDEFROMCAPTURE`：窗口照常显示，但不进 WGC/GDI 捕获
        // （Windows 10 2004+）。更老的系统退回 ShowWindow 隐藏（恢复时机由
        // 上层挪到覆盖层首帧上屏后，避免贴图在用户眼前消失再弹出）。
        if on {
            if WDA_EXCLUDE_STATE.load(Ordering::Acquire) != 2 {
                let ok =
                    unsafe { SetWindowDisplayAffinity(self.hwnd, WDA_EXCLUDEFROMCAPTURE) } != 0;
                if ok {
                    WDA_EXCLUDE_STATE.store(1, Ordering::Release);
                    // 正常情况下不会走到；若该窗口之前被回退隐藏过，顺手恢复。
                    if self.hidden_for_capture.swap(false, Ordering::AcqRel) {
                        unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
                    }
                    return;
                }
                WDA_EXCLUDE_STATE.store(2, Ordering::Release);
                tracing::debug!(
                    "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) 不可用，回退为隐藏贴图"
                );
            }
            if unsafe { IsWindowVisible(self.hwnd) } != 0 {
                unsafe { ShowWindow(self.hwnd, SW_HIDE) };
                self.hidden_for_capture.store(true, Ordering::Release);
            }
        } else {
            if WDA_EXCLUDE_STATE.load(Ordering::Acquire) != 2 {
                unsafe { SetWindowDisplayAffinity(self.hwnd, WDA_NONE) };
            }
            if self.hidden_for_capture.swap(false, Ordering::AcqRel) {
                unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
            }
        }
    }

    fn set_ime_position(&self, x: i32, y: i32) {
        unsafe {
            let himc = ImmGetContext(self.hwnd);
            if himc == 0 {
                return;
            }
            let point = POINT { x, y };
            let empty = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let composition = COMPOSITIONFORM {
                dwStyle: CFS_FORCE_POSITION,
                ptCurrentPos: point,
                rcArea: empty,
            };
            ImmSetCompositionWindow(himc, &composition);
            let candidate = CANDIDATEFORM {
                dwIndex: 0,
                dwStyle: CFS_POINT,
                ptCurrentPos: point,
                rcArea: empty,
            };
            ImmSetCandidateWindow(himc, &candidate);
        }
    }

    fn outer_rect(&self) -> Result<PhysicalRect> {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(self.hwnd, &mut rect) } != TRUE {
            return Err(PlatformError::win32("读取窗口矩形", unsafe {
                GetLastError()
            }));
        }
        Ok(PhysicalRect::new(
            rect.left,
            rect.top,
            (rect.right - rect.left).max(0) as u32,
            (rect.bottom - rect.top).max(0) as u32,
        ))
    }
}
