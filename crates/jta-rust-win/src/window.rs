//! 窗口平台特化（§7.3 `WindowExt`）。
//!
//! 这里集中所有 `WS_EX_*` / `SetWindowPos` / DWM / IME 细节；
//! `jta-rust-ui` 只通过 `raw-window-handle` 交出窗口，不写任何样式位。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use jta_rust_core::geom::PhysicalRect;
use jta_rust_platform::{PlatformError, Result, WindowExt};
use raw_window_handle::RawWindowHandle;
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT, RECT, SIZE, TRUE};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP,
    HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::Input::Ime::{
    CANDIDATEFORM, CFS_POINT, COMPOSITIONFORM, ImmGetContext, ImmSetCandidateWindow,
    ImmSetCompositionWindow,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongPtrW, GetWindowRect, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST,
    IsWindowVisible, SW_HIDE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOREDRAW, SWP_NOSIZE, SWP_NOZORDER, SetWindowDisplayAffinity,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

const CFS_FORCE_POSITION: u32 = 0x20;

/// `WDA_EXCLUDEFROMCAPTURE` 从 Windows 10 2004（build 19041）起才真正“从捕获中排除”。
/// 在更早的 Win10（1809/1903/1909，build < 19041）上，`SetWindowDisplayAffinity` 会返回成功，
/// 但系统按 `WDA_MONITOR` 处理（截图中出现纯黑块）——所以必须按 OS 构建号判断，不能看返回值。
const WDA_EXCLUDE_MIN_BUILD: u32 = 19041;

/// `SetWindowDisplayAffinity` 运行时调用失败缓存（仅在 build >= 19041 后启用 API 路径）：
/// 0 = 未探测，1 = 可用，2 = API 调用失败（回退 ShowWindow 隐藏）。
static WDA_EXCLUDE_STATE: AtomicU8 = AtomicU8::new(0);

#[repr(C)]
#[allow(non_snake_case)]
struct RtlOsVersionInfoW {
    dwOSVersionInfoSize: u32,
    dwMajorVersion: u32,
    dwMinorVersion: u32,
    dwBuildNumber: u32,
    dwPlatformId: u32,
    szCSDVersion: [u16; 128],
}

/// 用 `ntdll!RtlGetVersion` 读取真实构建号（不受 manifest 兼容声明影响，失败返回 0 走安全回退）。
fn current_windows_build() -> u32 {
    static BUILD: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *BUILD.get_or_init(|| unsafe {
        let mut name: Vec<u16> = "ntdll.dll".encode_utf16().collect();
        name.push(0);
        let module = GetModuleHandleW(name.as_ptr());
        if module == 0 {
            return 0;
        }
        let Some(proc) = GetProcAddress(module, c"RtlGetVersion".as_ptr() as _) else {
            return 0;
        };
        let func: unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32 =
            std::mem::transmute(proc);
        let mut info = RtlOsVersionInfoW {
            dwOSVersionInfoSize: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
            dwMajorVersion: 0,
            dwMinorVersion: 0,
            dwBuildNumber: 0,
            dwPlatformId: 0,
            szCSDVersion: [0; 128],
        };
        if func(&mut info) >= 0 {
            info.dwBuildNumber
        } else {
            0
        }
    })
}

fn supports_wda_exclude(build: u32) -> bool {
    build >= WDA_EXCLUDE_MIN_BUILD
}

/// 强制等待一次 DWM 桌面合成完成。用于抓屏前让贴图隐藏/显示排除生效，
/// 以及分层贴图上屏后确保合成器已拿到像素再关闭覆盖层。
pub fn flush_dwm_composition() {
    unsafe {
        let _ = DwmFlush();
    }
}

/// `present_layered` 用的 GDI 资源 RAII：先还原旧位图再删位图/DC，避免句柄泄漏。
struct LayeredResources {
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl LayeredResources {
    fn create(width: u32, height: u32) -> Option<(Self, *mut u8)> {
        unsafe {
            let screen_dc = GetDC(0);
            if screen_dc == 0 {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc == 0 {
                ReleaseDC(0, screen_dc);
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    // 负高度 = top-down DIB，与逐行 BGRA 顺序一致，无需翻转。
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [std::mem::zeroed()],
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(screen_dc, &info, DIB_RGB_COLORS, &mut bits, 0, 0);
            if bitmap == 0 || bits.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(0, screen_dc);
                return None;
            }
            let previous = SelectObject(mem_dc, bitmap as HGDIOBJ);
            Some((
                Self {
                    screen_dc,
                    mem_dc,
                    bitmap,
                    previous,
                },
                bits as *mut u8,
            ))
        }
    }
}

impl Drop for LayeredResources {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.previous);
            DeleteObject(self.bitmap as HGDIOBJ);
            DeleteDC(self.mem_dc);
            ReleaseDC(0, self.screen_dc);
        }
    }
}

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
        // WS_EX_TRANSPARENT 改变命中测试必须带 SWP_FRAMECHANGED 才立即生效（§5.4），
        // 但叠加 SWP_NOREDRAW 避免触发 WM_PAINT 导致分层位图闪帧；样式未变时零调用。
        let old_style = unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) } as u32;
        let mut new_style = old_style;
        if on {
            new_style |= WS_EX_LAYERED | WS_EX_TRANSPARENT;
        } else {
            new_style &= !WS_EX_TRANSPARENT;
        }
        if old_style == new_style {
            return;
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, new_style as isize);
            SetWindowPos(
                self.hwnd,
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | SWP_NOOWNERZORDER
                    | SWP_NOREDRAW
                    | SWP_FRAMECHANGED,
            );
        }
    }

    fn set_always_on_top(&self, on: bool) {
        let style = unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) } as u32;
        if (style & WS_EX_TOPMOST != 0) == on {
            return;
        }
        unsafe {
            SetWindowPos(
                self.hwnd,
                if on { HWND_TOPMOST } else { HWND_NOTOPMOST },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOREDRAW,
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
        // `DWMWA_CLOAKED` 是只读属性；WDA_EXCLUDEFROMCAPTURE 只在 Win10 2004+（19041+）
        // 才真正把窗口从捕获中排除。更早的 Win10 上该 API 返回 TRUE 却按 WDA_MONITOR
        // 画黑块，所以旧系统直接走 ShowWindow 隐藏/恢复，恢复时机由上层控制。
        let build = current_windows_build();
        if !supports_wda_exclude(build) {
            if on {
                unsafe {
                    SetWindowDisplayAffinity(self.hwnd, WDA_NONE);
                    if IsWindowVisible(self.hwnd) != 0 {
                        ShowWindow(self.hwnd, SW_HIDE);
                        self.hidden_for_capture.store(true, Ordering::Release);
                    }
                }
            } else {
                unsafe { SetWindowDisplayAffinity(self.hwnd, WDA_NONE) };
                if self.hidden_for_capture.swap(false, Ordering::AcqRel) {
                    unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
                }
            }
            return;
        }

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
                    build,
                    "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) 调用失败，回退为隐藏贴图"
                );
            }
            unsafe { SetWindowDisplayAffinity(self.hwnd, WDA_NONE) };
            if unsafe { IsWindowVisible(self.hwnd) } != 0 {
                unsafe { ShowWindow(self.hwnd, SW_HIDE) };
                self.hidden_for_capture.store(true, Ordering::Release);
            }
        } else {
            unsafe { SetWindowDisplayAffinity(self.hwnd, WDA_NONE) };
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

impl WinWindow {
    /// 用分层窗口逐像素合成呈现预乘 BGRA 帧，并原子更新位置与尺寸。
    ///
    /// 背景：wgpu 24 的 DX12 HWND 交换链固定 `DXGI_ALPHA_MODE_IGNORE` 且只上报 `Opaque`，
    /// 实测 Windows 的 Vulkan WSI 也常只给 `Opaque`；用透明交换链时 `Clear(TRANSPARENT)`
    /// 的边距会变成纯黑矩形。改为离屏渲染后经 `UpdateLayeredWindow` 交给 DWM 做逐像素合成，
    /// 在所有 Windows 10 显卡/驱动上都得到真正的像素级透明与平滑透明度调节，且不再触发
    /// 交换链 ResizeBuffers / Outdated 闪烁。`show` 为 true 时在像素写入后显示并 flush DWM。
    pub fn present_layered(
        &self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        bgra: &[u8],
        show: bool,
    ) -> bool {
        if !layered_bgra_len_matches(width, height, bgra.len()) {
            tracing::warn!(
                width,
                height,
                len = bgra.len(),
                "分层贴图像素长度不一致，拒绝呈现"
            );
            return false;
        }
        unsafe {
            let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32;
            if style & WS_EX_LAYERED == 0 {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, (style | WS_EX_LAYERED) as isize);
            }
        }
        let Some((res, bits)) = LayeredResources::create(width, height) else {
            tracing::warn!("创建分层贴图 DIB 资源失败");
            return false;
        };
        unsafe {
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits, bgra.len());
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let dst = POINT { x, y };
            let size = SIZE {
                cx: width as i32,
                cy: height as i32,
            };
            let src = POINT { x: 0, y: 0 };
            let ok = UpdateLayeredWindow(
                self.hwnd,
                res.screen_dc,
                &dst,
                &size,
                res.mem_dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
            drop(res);
            if ok == 0 {
                tracing::warn!(err = GetLastError(), "UpdateLayeredWindow 呈现失败");
                return false;
            }
            if show {
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.reapply_after_show(true);
                flush_dwm_composition();
            }
        }
        true
    }
}

fn layered_bgra_len_matches(width: u32, height: u32, len: usize) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    u64::try_from(len).ok().is_some_and(|n| {
        u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
            == Some(n)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wda_exclude_requires_build_19041_and_never_relies_on_api_return_alone() {
        assert!(supports_wda_exclude(19041));
        assert!(supports_wda_exclude(19045), "Win10 22H2 支持真正排除");
        assert!(supports_wda_exclude(22631), "Windows 11 支持真正排除");
        assert!(!supports_wda_exclude(19040), "19041 前一位构建号不支持");
        assert!(
            !supports_wda_exclude(18363),
            "Win10 1909 会把 WDA 当 WDA_MONITOR"
        );
        assert!(!supports_wda_exclude(18362), "Win10 1903 不支持真正排除");
        assert!(!supports_wda_exclude(17763), "Win10 1809 不支持真正排除");
        assert!(
            !supports_wda_exclude(0),
            "读取系统版本失败时必须走安全隐藏回退"
        );
    }

    #[test]
    fn layered_bgra_validation_rejects_zero_dims_and_wrong_length() {
        assert!(layered_bgra_len_matches(2, 3, 24));
        assert!(layered_bgra_len_matches(1920, 1080, 1920 * 1080 * 4));
        assert!(!layered_bgra_len_matches(0, 3, 0));
        assert!(!layered_bgra_len_matches(3, 0, 0));
        assert!(!layered_bgra_len_matches(2, 3, 23));
        assert!(!layered_bgra_len_matches(2, 3, 25));
        assert!(!layered_bgra_len_matches(u32::MAX, u32::MAX, usize::MAX));
        assert!(!layered_bgra_len_matches(u32::MAX, 0, 0));
    }
}
