//! 单事件循环 + 多窗口调度（§9.1 / §8.4）。
//!
//! winit 0.30 规定**每进程只能有一个 `EventLoop`**，Windows 后端还要求它在主线程创建。
//! 早期实现让覆盖层、贴图、设置各自在子线程 `EventLoop::new()`，热键触发后必然 panic
//! （第二事件循环）或窗口根本不出现。现在只有主线程这一个循环：
//!
//! - 后台线程（热键、抓屏、剪贴板）通过 [`dispatch`] 投递 [`UiCommand`]；
//! - `Hub` 在 `user_event` 里创建对应 view 的窗口；
//! - `window_event` 按 `WindowId` 找到属主 view 并转发；
//! - view 结束后只回收自己，**不退出循环**（托盘常驻）。
//!
//! CLI 仍可走各模块自带的 `run()`：那是独立进程，只有一个循环。

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tracing::{info, warn};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::WindowId;

use crate::long_capture::{LongCaptureApp, LongCaptureJob};
use crate::overlay::{FrozenFrame, Outcome, Overlay, OverlayOptions};
use crate::pin::{PinApp, PinImage, PinOptions};
use crate::settings::{SettingsApp, SettingsOptions};

/// 覆盖层/贴图/设置全部空闲后，等待多久释放隐藏窗口与共享 GPU。
/// 取值兼顾「连续截图仍复用」与「长时间挂机不占显存/私有内存」。
const IDLE_RELEASE: Duration = Duration::from_secs(60);

/// 「贴图」交接的最长等待：超时仍未见贴图首帧就恢复/释放旧窗口等待状态，避免卡死。
const PIN_HANDOFF_TIMEOUT: Duration = Duration::from_millis(800);

/// 从任意线程投递给 UI 主线程的命令。
pub enum UiCommand {
    Overlay(Box<OverlayJob>),
    Pins(PinJob),
    Settings(Box<SettingsJob>),
    LongCapture(Box<LongCaptureJob>),
    /// 截图「贴图」路径：新贴图首帧已经上屏，可以隐藏覆盖层了。
    PinPresented,
    Quit,
}

pub struct OverlayJob {
    pub frame: FrozenFrame,
    pub options: OverlayOptions,
    /// 覆盖层结局回传；调用方（抓屏线程）据此裁剪/落盘/写剪贴板。
    pub reply: Sender<Result<Outcome>>,
}

pub struct PinJob {
    pub images: Vec<PinImage>,
    pub options: PinOptions,
    /// 长截图预览点「贴图」时为 true：预览窗保持可见到新贴图首帧上屏后再关闭；
    /// 若贴图创建失败/超时则保留预览窗，避免用户丢失刚拼好的长图。
    pub close_long_capture_on_pin: bool,
}

pub struct SettingsJob {
    pub options: SettingsOptions,
}

fn proxy_slot() -> &'static Mutex<Option<EventLoopProxy<UiCommand>>> {
    static PROXY: OnceLock<Mutex<Option<EventLoopProxy<UiCommand>>>> = OnceLock::new();
    PROXY.get_or_init(|| Mutex::new(None))
}

/// 投递一条 UI 命令。UI 循环未就绪或已退出时返回错误，调用方负责提示。
pub fn dispatch(command: UiCommand) -> Result<()> {
    let guard = proxy_slot()
        .lock()
        .map_err(|_| anyhow!("UI 代理锁被污染"))?;
    let Some(proxy) = guard.as_ref() else {
        return Err(anyhow!("UI 事件循环尚未就绪"));
    };
    proxy
        .send_event(command)
        .map_err(|_| anyhow!("UI 事件循环已退出"))
}

/// 托盘「退出」：走同一个循环，保证窗口与 GPU 资源按顺序释放。
pub fn request_quit() {
    let _ = dispatch(UiCommand::Quit);
}

#[derive(Default)]
pub struct Hub {
    overlay: Option<Overlay>,
    overlay_reply: Option<Sender<Result<Outcome>>>,
    pins: Option<PinApp>,
    settings: Option<SettingsApp>,
    long_capture: Option<LongCaptureApp>,
    /// 所有视图都空闲的起始时间；用于延迟回收 GPU 与隐藏窗口。
    idle_since: Option<Instant>,
    /// 「贴图」提交后覆盖层保持可见的截止时间；贴图首帧上屏或超时后释放。
    overlay_hold_until: Option<Instant>,
    /// 长截图预览转贴图：预览窗保持可见的截止时间；贴图首帧上屏后关闭，超时也保留预览。
    long_capture_hold_until: Option<Instant>,
}

impl Hub {
    fn open_overlay(&mut self, event_loop: &ActiveEventLoop, job: OverlayJob) {
        if let Some(overlay) = self.overlay.as_mut() {
            if overlay.is_active() {
                let _ = job
                    .reply
                    .send(Err(anyhow!("截图覆盖层已打开，忽略重复触发的热键")));
                return;
            }
            match overlay.reactivate(job.frame, job.options) {
                Ok(()) => {
                    info!("覆盖层已打开（复用预创建窗口）");
                    self.overlay_reply = Some(job.reply);
                }
                Err(err) => {
                    warn!(%err, "复用覆盖层失败");
                    let _ = job.reply.send(Err(err));
                }
            }
            return;
        }
        let mut overlay = match Overlay::new(job.frame, job.options) {
            Ok(overlay) => overlay,
            Err(err) => {
                let _ = job.reply.send(Err(err));
                return;
            }
        };
        match overlay.open(event_loop) {
            Ok(()) => {
                info!("覆盖层已打开");
                self.overlay = Some(overlay);
                self.overlay_reply = Some(job.reply);
            }
            Err(err) => {
                warn!(%err, "打开覆盖层失败");
                let _ = job.reply.send(Err(err));
            }
        }
    }

    fn finish_overlay(&mut self) {
        let Some(overlay) = self.overlay.as_mut() else {
            return;
        };
        let outcome = overlay.take_outcome();
        info!(?outcome, "覆盖层结束");
        // 「贴图」路径先保留冻结帧可见：等新贴图首帧上屏后再隐藏，
        // 否则覆盖层消失与贴图出现之间会露出实时桌面，形成一次闪屏。
        let hold_for_pin = matches!(&outcome, Outcome::Pin(_));
        if let Some(reply) = self.overlay_reply.take() {
            let _ = reply.send(Ok(outcome));
        }
        if hold_for_pin {
            overlay.hold_for_pin();
            self.overlay_hold_until = Some(Instant::now() + PIN_HANDOFF_TIMEOUT);
            info!("等待贴图首帧上屏后再关闭覆盖层");
            return;
        }
        self.release_overlay();
    }

    /// 隐藏覆盖层（保留交换链尺寸供下次复用），并短暂屏蔽 Esc 穿透。
    fn release_overlay(&mut self) {
        self.overlay_hold_until = None;
        if let Some(overlay) = self.overlay.as_mut() {
            // 释放冻结帧/纹理，但保留窗口与 GPU 管线给下一次热键（§9.1）。
            overlay.deactivate();
        }
        // 覆盖层关闭会改变前台窗口；同一个 Esc 可能被再次投递到贴图窗口。
        if let Some(pins) = self.pins.as_mut() {
            pins.suppress_escape_for(std::time::Duration::from_millis(250));
        }
    }

    fn open_pins(&mut self, event_loop: &ActiveEventLoop, job: PinJob) {
        if self.pins.is_none() {
            self.pins = Some(PinApp::new(job.options));
        }
        let hold_for_long_capture = job.close_long_capture_on_pin && self.long_capture.is_some();
        if hold_for_long_capture {
            self.long_capture_hold_until = Some(Instant::now() + PIN_HANDOFF_TIMEOUT);
        }
        let hold_for_pin =
            self.overlay_hold_until.is_some() || self.long_capture_hold_until.is_some();
        if let Some(pins) = self.pins.as_mut() {
            let count = job.images.len();
            if hold_for_pin {
                pins.set_first_present_callback(Arc::new(|| {
                    let _ = dispatch(UiCommand::PinPresented);
                }));
            }
            pins.add(event_loop, job.images);
            if pins.is_empty() {
                warn!(count, "贴图窗口创建后立即为空");
                self.pins = None;
            } else {
                info!(count, "贴图窗口已创建");
            }
        }
    }

    fn open_settings(&mut self, event_loop: &ActiveEventLoop, job: SettingsJob) {
        if let Some(settings) = self.settings.as_ref() {
            settings.focus();
            return;
        }
        let mut settings = SettingsApp::new(job.options);
        match settings.open(event_loop) {
            Ok(()) => {
                info!("设置窗口已打开");
                self.settings = Some(settings);
            }
            Err(err) => warn!(%err, "打开设置窗口失败"),
        }
    }

    fn open_long_capture(&mut self, event_loop: &ActiveEventLoop, job: LongCaptureJob) {
        if self.long_capture.is_some() {
            warn!("已有长截图窗口，忽略重复任务");
            if let Ok(mut shared) = job.shared.lock() {
                shared.closed = true;
            }
            return;
        }
        let shared = job.shared.clone();
        let mut app = LongCaptureApp::new(job);
        match app.open(event_loop) {
            Ok(()) => {
                info!("长截图 HUD 已打开");
                self.long_capture = Some(app);
            }
            Err(err) => {
                warn!(%err, "打开长截图窗口失败");
                if let Ok(mut shared) = shared.lock() {
                    shared.closed = true;
                }
            }
        }
    }
}

impl ApplicationHandler<UiCommand> for Hub {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        // 不在启动阶段预创建覆盖层/GPU：冷启动内存优先，首次 F1 时按需创建。
        // 覆盖层首帧在隐藏窗口里渲染完成后再显示，因此也没有白闪。
        info!("UI 事件循环就绪（单循环 + 多窗口，资源按需创建）");
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, command: UiCommand) {
        match command {
            UiCommand::Overlay(job) => self.open_overlay(event_loop, *job),
            UiCommand::Pins(job) => self.open_pins(event_loop, job),
            UiCommand::Settings(job) => self.open_settings(event_loop, *job),
            UiCommand::LongCapture(job) => self.open_long_capture(event_loop, *job),
            UiCommand::PinPresented => {
                if self.overlay_hold_until.is_some() {
                    info!("贴图首帧已上屏，关闭覆盖层");
                    self.release_overlay();
                }
                if self.long_capture_hold_until.take().is_some() {
                    info!("贴图首帧已上屏，关闭长截图预览窗");
                    if let Some(mut preview) = self.long_capture.take() {
                        preview.dismiss_for_pin_handoff();
                    }
                }
            }
            UiCommand::Quit => {
                // 覆盖层还开着时先给它一个取消结局，避免抓屏线程永远等下去。
                self.finish_overlay();
                info!("收到退出命令");
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self
            .overlay
            .as_ref()
            .is_some_and(|overlay| overlay.window_id() == Some(window_id))
        {
            let done = self
                .overlay
                .as_mut()
                .is_some_and(|overlay| overlay.handle_event(event));
            if done {
                self.finish_overlay();
            }
            return;
        }

        if self
            .pins
            .as_ref()
            .is_some_and(|pins| pins.contains(window_id))
        {
            let empty = self
                .pins
                .as_mut()
                .is_some_and(|pins| pins.handle_event(window_id, event));
            if empty {
                info!(?window_id, "最后一张贴图已关闭，回收贴图 view");
                self.pins = None;
            }
            return;
        }

        if self
            .settings
            .as_ref()
            .is_some_and(|settings| settings.window_id() == Some(window_id))
        {
            let closed = self
                .settings
                .as_mut()
                .is_some_and(|settings| settings.handle_event(event));
            if closed {
                self.settings = None;
            }
            return;
        }

        if self
            .long_capture
            .as_ref()
            .is_some_and(|app| app.window_id() == Some(window_id))
        {
            let closed = self
                .long_capture
                .as_mut()
                .is_some_and(|app| app.handle_event(event));
            if closed {
                info!("长截图窗口已关闭");
                self.long_capture = None;
                self.long_capture_hold_until = None;
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.overlay.as_mut().is_some_and(Overlay::tick) {
            self.finish_overlay();
        }
        if self.pins.as_mut().is_some_and(|pins| {
            pins.tick();
            pins.is_empty()
        }) {
            self.pins = None;
        }
        if self.settings.as_mut().is_some_and(SettingsApp::tick) {
            self.settings = None;
        }
        if self
            .long_capture
            .as_mut()
            .is_some_and(|app| app.tick(event_loop))
        {
            info!("长截图窗口已回收");
            self.long_capture = None;
            self.long_capture_hold_until = None;
        }

        // 穿透热区与位置持久化需要 50 ms 级轮询；其余时间保持 Wait，不空转。
        let mut next_wake = self
            .pins
            .as_ref()
            .is_some_and(PinApp::needs_poll)
            .then(|| Instant::now() + Duration::from_millis(50));
        // 长截图 HUD 由后台线程写进度，UI 侧按 100 ms 轮询即可。
        if self
            .long_capture
            .as_ref()
            .is_some_and(LongCaptureApp::needs_poll)
        {
            let wake = Instant::now() + Duration::from_millis(100);
            next_wake = Some(next_wake.map_or(wake, |current| current.min(wake)));
        }
        // 「贴图」交接超时：贴图创建失败/首帧迟迟不上屏时，不能让覆盖层一直挂着。
        if let Some(deadline) = self.overlay_hold_until {
            if Instant::now() >= deadline {
                warn!("等待贴图首帧超时，恢复隐藏覆盖层");
                self.release_overlay();
            } else {
                next_wake = Some(next_wake.map_or(deadline, |current| current.min(deadline)));
            }
        }
        // 长截图转贴图超时：保留预览窗，避免把用户的长图结果关掉；只解除等待。
        if let Some(deadline) = self.long_capture_hold_until {
            if Instant::now() >= deadline {
                warn!("等待长截图转贴图首帧超时，保留预览窗");
                self.long_capture_hold_until = None;
            } else {
                next_wake = Some(next_wake.map_or(deadline, |current| current.min(deadline)));
            }
        }

        // 空闲回收：没有任何视图在用 GPU 时，延迟释放隐藏覆盖层与共享设备，
        // 避免常驻进程在截图结束后长期占用显存/Private Bytes。
        let idle = self
            .overlay
            .as_ref()
            .is_none_or(|overlay| !overlay.is_active())
            && self.overlay_reply.is_none()
            && self.pins.is_none()
            && self.settings.is_none()
            && self.long_capture.is_none();
        let has_cached_gpu = self.overlay.is_some() || crate::overlay::has_gpu();
        if idle && has_cached_gpu {
            let since = *self.idle_since.get_or_insert_with(Instant::now);
            let deadline = since + IDLE_RELEASE;
            if Instant::now() >= deadline {
                self.overlay = None;
                crate::overlay::release_gpu();
                self.idle_since = None;
                info!(
                    seconds = IDLE_RELEASE.as_secs(),
                    "空闲超时，已释放覆盖层窗口与 GPU 资源"
                );
            } else {
                next_wake = Some(next_wake.map_or(deadline, |wake| wake.min(deadline)));
            }
        } else {
            self.idle_since = None;
        }

        event_loop.set_control_flow(match next_wake {
            Some(wake) => ControlFlow::WaitUntil(wake),
            None => ControlFlow::Wait,
        });
    }
}

/// 启动主事件循环。**必须在主线程调用，且整个进程只能调用一次。**
pub fn run() -> Result<()> {
    let event_loop = EventLoop::<UiCommand>::with_user_event()
        .build()
        .context("创建 UI 事件循环失败")?;
    event_loop.set_control_flow(ControlFlow::Wait);

    {
        let mut guard = proxy_slot()
            .lock()
            .map_err(|_| anyhow!("UI 代理锁被污染"))?;
        *guard = Some(event_loop.create_proxy());
    }

    let mut hub = Hub::default();
    event_loop
        .run_app(&mut hub)
        .context("UI 事件循环异常退出")?;

    if let Ok(mut guard) = proxy_slot().lock() {
        *guard = None;
    }
    Ok(())
}
