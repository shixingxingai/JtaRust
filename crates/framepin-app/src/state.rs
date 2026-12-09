//! 应用状态机（规格书 §4.4）。
//!
//! 状态与迁移集中在这里：窗口回调只负责把用户动作翻译成 [`AppEvent`]，
//! 再执行 [`reduce`] 产出的 [`Command`]。`Selecting/Annotating` 的内部拖拽细节
//! 仍留在覆盖层（它有像素级上下文），但**状态归属**由本模块裁决。
//!
//! 迁移矩阵的每一行在文件末尾都有一条表驱动测试；新增行必须同时补测试。

/// 应用级状态。`Pinning` 只表示「正在创建贴图」这一瞬间，不代表屏幕上有贴图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    Idle,
    Selecting,
    Annotating,
    Committed,
    Pinning,
    /// 长截图正在自动滚动采集；期间拒绝新的截图/贴图热键。
    LongCapturing,
}

/// 全局热键的语义分类（平台层只给 `HotkeyId`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyKind {
    Capture,
    Pin,
}

/// 提交目标决定 command 的落点（§4.4 `Commit(Clipboard/Save/Pin)`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitTarget {
    Clipboard,
    Save,
    Pin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppEvent {
    Hotkey(HotkeyKind),
    TrayShowSettings,
    PointerDown,
    PointerDrag,
    PointerUp {
        valid: bool,
    },
    /// `annotations` 区分「有未提交图元」与「空标注」两条 Esc 迁移。
    Esc {
        annotations: bool,
    },
    Edit,
    Commit(CommitTarget),
    CommitDone,
    /// 保存对话框被取消：回到 Annotating，**不丢图元**。
    CommitCancel,
    PinCreated(bool),
    PinClose,
    PinCloseAll,
    /// 覆盖层被用户取消（右上角关闭 / 空选区松手）。
    OverlayCancelled,
    /// 覆盖层选择了「长截图」，开始自动滚动采集。
    LongCaptureStart,
    /// 长截图采集/预览流程结束（成功、取消或失败）。
    LongCaptureDone,
    /// 抓屏或覆盖层初始化失败。
    CaptureAborted,
    /// 全屏截图（不进覆盖层）结束，用来把 Selecting 收回 Idle。
    CaptureFinished,
    DisplayChanged,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Capture,
    CloakPins,
    ShowOverlay,
    ShowToolbar,
    CloseOverlay,
    ReleaseFrame,
    DiscardAnnotations,
    DiscardSelection,
    Rasterize(CommitTarget),
    Notify(&'static str),
    ReadClipboard,
    CreatePin,
    ShowPin,
    DestroyPin,
    DestroyAllPins,
    OpenSettings,
    RecomputeDesktop,
    Exit,
}

/// 纯函数：给定当前状态与事件，返回下一状态与该执行的命令。
pub fn reduce(state: AppState, event: AppEvent) -> (AppState, Vec<Command>) {
    use AppEvent as E;
    use AppState as S;
    use Command as C;

    match (state, event) {
        // ── Idle ────────────────────────────────────────────────────────
        (S::Idle, E::Hotkey(HotkeyKind::Capture)) => {
            (S::Selecting, vec![C::Capture, C::CloakPins, C::ShowOverlay])
        }
        (S::Idle, E::Hotkey(HotkeyKind::Pin)) => (S::Pinning, vec![C::ReadClipboard, C::CreatePin]),
        (S::Idle, E::TrayShowSettings) => (S::Idle, vec![C::OpenSettings]),

        // ── Selecting ───────────────────────────────────────────────────
        (S::Selecting, E::PointerDown | E::PointerDrag) => (S::Selecting, Vec::new()),
        (S::Selecting, E::PointerUp { valid: true }) => (S::Annotating, vec![C::ShowToolbar]),
        (S::Selecting, E::PointerUp { valid: false }) | (S::Selecting, E::Esc { .. }) => {
            (S::Idle, vec![C::CloseOverlay, C::ReleaseFrame])
        }

        // ── Annotating ──────────────────────────────────────────────────
        (S::Annotating, E::Edit) => (S::Annotating, Vec::new()),
        (S::Annotating, E::LongCaptureStart) => (S::LongCapturing, Vec::new()),
        (S::Annotating, E::Esc { annotations: true }) => {
            // 整批丢弃（一次按完），保留选区回到框选。
            (S::Selecting, vec![C::DiscardAnnotations])
        }
        (S::Annotating, E::Esc { annotations: false }) => (S::Selecting, vec![C::DiscardSelection]),
        (S::Annotating, E::Commit(target)) => (S::Committed, vec![C::Rasterize(target)]),

        // ── Committed ───────────────────────────────────────────────────
        (S::Committed, E::CommitDone) => (S::Idle, vec![C::CloseOverlay, C::ReleaseFrame]),
        (S::Committed, E::Esc { .. }) => (
            S::Idle,
            vec![
                C::CloseOverlay,
                C::ReleaseFrame,
                C::Notify("已取消未完成的写入"),
            ],
        ),
        (S::Committed, E::CommitCancel) => (S::Annotating, Vec::new()),

        // ── Pinning ─────────────────────────────────────────────────────
        (S::Pinning, E::PinCreated(true)) => (S::Idle, vec![C::ShowPin]),
        (S::Pinning, E::PinCreated(false)) => (S::Idle, vec![C::Notify("贴图创建失败")]),

        // ── LongCapturing ───────────────────────────────────────────────
        (S::LongCapturing, E::LongCaptureDone) => (S::Idle, Vec::new()),

        // ── 覆盖层独占输入：丢弃插队的贴图热键 ──────────────────────────
        (S::Selecting | S::Annotating | S::Committed, E::Hotkey(HotkeyKind::Pin)) => {
            (state, Vec::new())
        }

        // ── 任意状态 ────────────────────────────────────────────────────
        (_, E::PinClose) => (state, vec![C::DestroyPin]),
        (_, E::PinCloseAll) => (state, vec![C::DestroyAllPins]),
        (_, E::DisplayChanged) => (state, vec![C::RecomputeDesktop]),
        (_, E::Quit) => (S::Idle, vec![C::Exit]),
        (S::Selecting | S::Annotating, E::OverlayCancelled | E::CaptureAborted) => {
            (S::Idle, vec![C::ReleaseFrame])
        }
        (S::Selecting, E::CaptureFinished) => (S::Idle, vec![C::ReleaseFrame]),
        (_, E::OverlayCancelled | E::CaptureAborted) => (state, Vec::new()),

        // 未定义组合一律保持原状态，不产生副作用。
        _ => (state, Vec::new()),
    }
}

/// 带状态的应用级 reducer；GUI 常驻进程只持有一个实例。
#[derive(Debug)]
pub struct Reducer {
    state: AppState,
}

impl Default for Reducer {
    fn default() -> Self {
        Self {
            state: AppState::Idle,
        }
    }
}

impl Reducer {
    pub fn state(&self) -> AppState {
        self.state
    }

    pub fn dispatch(&mut self, event: AppEvent) -> Vec<Command> {
        let (next, commands) = reduce(self.state, event);
        self.state = next;
        commands
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 规格书 §4.4 迁移矩阵，逐行照抄。
    const MATRIX: &[(AppState, AppEvent, AppState, &[Command])] = &[
        (
            AppState::Idle,
            AppEvent::Hotkey(HotkeyKind::Capture),
            AppState::Selecting,
            &[Command::Capture, Command::CloakPins, Command::ShowOverlay],
        ),
        (
            AppState::Idle,
            AppEvent::Hotkey(HotkeyKind::Pin),
            AppState::Pinning,
            &[Command::ReadClipboard, Command::CreatePin],
        ),
        (
            AppState::Pinning,
            AppEvent::PinCreated(true),
            AppState::Idle,
            &[Command::ShowPin],
        ),
        (
            AppState::Pinning,
            AppEvent::PinCreated(false),
            AppState::Idle,
            &[Command::Notify("贴图创建失败")],
        ),
        (
            AppState::Idle,
            AppEvent::TrayShowSettings,
            AppState::Idle,
            &[Command::OpenSettings],
        ),
        (
            AppState::Selecting,
            AppEvent::PointerDown,
            AppState::Selecting,
            &[],
        ),
        (
            AppState::Selecting,
            AppEvent::PointerDrag,
            AppState::Selecting,
            &[],
        ),
        (
            AppState::Selecting,
            AppEvent::PointerUp { valid: true },
            AppState::Annotating,
            &[Command::ShowToolbar],
        ),
        (
            AppState::Selecting,
            AppEvent::PointerUp { valid: false },
            AppState::Idle,
            &[Command::CloseOverlay, Command::ReleaseFrame],
        ),
        (
            AppState::Selecting,
            AppEvent::Esc { annotations: false },
            AppState::Idle,
            &[Command::CloseOverlay, Command::ReleaseFrame],
        ),
        (
            AppState::Annotating,
            AppEvent::Edit,
            AppState::Annotating,
            &[],
        ),
        (
            AppState::Annotating,
            AppEvent::Esc { annotations: true },
            AppState::Selecting,
            &[Command::DiscardAnnotations],
        ),
        (
            AppState::Annotating,
            AppEvent::Esc { annotations: false },
            AppState::Selecting,
            &[Command::DiscardSelection],
        ),
        (
            AppState::Annotating,
            AppEvent::Commit(CommitTarget::Clipboard),
            AppState::Committed,
            &[Command::Rasterize(CommitTarget::Clipboard)],
        ),
        (
            AppState::Committed,
            AppEvent::CommitDone,
            AppState::Idle,
            &[Command::CloseOverlay, Command::ReleaseFrame],
        ),
        (
            AppState::Committed,
            AppEvent::Esc { annotations: false },
            AppState::Idle,
            &[
                Command::CloseOverlay,
                Command::ReleaseFrame,
                Command::Notify("已取消未完成的写入"),
            ],
        ),
        (
            AppState::Committed,
            AppEvent::CommitCancel,
            AppState::Annotating,
            &[],
        ),
        (
            AppState::Annotating,
            AppEvent::LongCaptureStart,
            AppState::LongCapturing,
            &[],
        ),
        (
            AppState::LongCapturing,
            AppEvent::LongCaptureDone,
            AppState::Idle,
            &[],
        ),
        (
            AppState::Selecting,
            AppEvent::Hotkey(HotkeyKind::Pin),
            AppState::Selecting,
            &[],
        ),
        (
            AppState::Annotating,
            AppEvent::Hotkey(HotkeyKind::Pin),
            AppState::Annotating,
            &[],
        ),
        (
            AppState::Committed,
            AppEvent::Hotkey(HotkeyKind::Pin),
            AppState::Committed,
            &[],
        ),
        (
            AppState::Idle,
            AppEvent::PinClose,
            AppState::Idle,
            &[Command::DestroyPin],
        ),
        (
            AppState::Annotating,
            AppEvent::PinCloseAll,
            AppState::Annotating,
            &[Command::DestroyAllPins],
        ),
        (
            AppState::Selecting,
            AppEvent::Quit,
            AppState::Idle,
            &[Command::Exit],
        ),
        (
            AppState::Committed,
            AppEvent::DisplayChanged,
            AppState::Committed,
            &[Command::RecomputeDesktop],
        ),
    ];

    #[test]
    fn every_matrix_row_matches() {
        for (index, (state, event, next, commands)) in MATRIX.iter().enumerate() {
            let (actual_state, actual_commands) = reduce(*state, *event);
            assert_eq!(
                actual_state,
                *next,
                "第 {} 行 {state:?} + {event:?} 的下一状态不符",
                index + 1
            );
            assert_eq!(
                actual_commands,
                commands.to_vec(),
                "第 {} 行 {state:?} + {event:?} 的命令不符",
                index + 1
            );
        }
        assert_eq!(MATRIX.len(), 26, "矩阵行数变化时必须同步 spec");
    }

    #[test]
    fn undecided_combinations_are_noops() {
        // 覆盖层打开时再按截图热键：矩阵没定义，必须保持原状态且不产生命令。
        for state in [
            AppState::Selecting,
            AppState::Annotating,
            AppState::Committed,
            AppState::LongCapturing,
        ] {
            let (next, commands) = reduce(state, AppEvent::Hotkey(HotkeyKind::Capture));
            assert_eq!(next, state);
            assert!(commands.is_empty());
        }
        // Idle 收到 Commit/CommitDone 也不该乱跑。
        assert_eq!(
            reduce(AppState::Idle, AppEvent::CommitDone).0,
            AppState::Idle
        );
        assert!(reduce(AppState::Idle, AppEvent::CommitDone).1.is_empty());
    }

    #[test]
    fn reducer_tracks_state_across_a_capture() {
        let mut reducer = Reducer::default();
        assert_eq!(reducer.state(), AppState::Idle);
        assert!(
            reducer
                .dispatch(AppEvent::Hotkey(HotkeyKind::Capture))
                .contains(&Command::Capture)
        );
        assert_eq!(reducer.state(), AppState::Selecting);
        reducer.dispatch(AppEvent::PointerUp { valid: true });
        assert_eq!(reducer.state(), AppState::Annotating);
        reducer.dispatch(AppEvent::Commit(CommitTarget::Save));
        assert_eq!(reducer.state(), AppState::Committed);
        reducer.dispatch(AppEvent::CommitDone);
        assert_eq!(reducer.state(), AppState::Idle);
    }

    #[test]
    fn esc_on_annotating_keeps_selection() {
        let (next, commands) = reduce(AppState::Annotating, AppEvent::Esc { annotations: true });
        assert_eq!(next, AppState::Selecting, "Esc 只丢标注，不退到 Idle");
        assert_eq!(commands, vec![Command::DiscardAnnotations]);
    }
}
