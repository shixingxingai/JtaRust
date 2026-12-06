//! v1 最小 i18n key 层（规格书 §15-7 / SYS-06）。
//!
//! v1 只提供简体中文一份语言包，但所有用户可见文案必须通过 key 取，
//! 不允许散落在窗口/按钮代码里。日志文案不在此列（对开发者说的）。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    AppName,
    TrayCapture,
    TrayPinClipboard,
    TrayTogglePins,
    TrayHistory,
    TraySettings,
    TrayExit,

    NotifyHotkeyTitle,
    NotifyHotkeyBody,
    NotifyCaptureFailedTitle,
    NotifyCaptureFailedBody,
    NotifyFullscreenFailedTitle,
    NotifyCaptureBusy,
    NotifyPinFailedTitle,
    NotifyNoClipboardImage,
    NotifyReadClipboardFailed,
    NotifyPinBudget,
    NotifyAutostartFailed,
    NotifySaveSettingsFailed,
    NotifyOpenSettingsFailed,
    NotifyHotkeyApplyFailed,
    NotifySaveCancelled,
    SaveDialogFilter,

    OverlaySelect,
    OverlayCopy,
    OverlaySave,
    OverlayPin,
    OverlayCancel,
    OverlayWidth,
    OverlayRecent,
    OverlayCopyHint,
    OverlaySaveHint,
    OverlayPinHint,
    OverlayCancelHint,
    OverlayTextPlaceholder,
    OverlayTextHint,
    OverlayResetStep,

    ToolRect,
    ToolEllipse,
    ToolLine,
    ToolArrow,
    ToolPen,
    ToolHighlighter,
    ToolText,
    ToolStep,
    ToolEraser,

    SettingsTitle,
    SettingsGeneral,
    SettingsAutostart,
    SettingsSingleInstance,
    SettingsTheme,
    SettingsAutostartHint,
    SettingsHotkeys,
    SettingsHotkeyCapture,
    SettingsHotkeyRepeat,
    SettingsHotkeyPin,
    SettingsHotkeyTogglePins,
    SettingsHotkeyFullscreen,
    SettingsHotkeySettings,
    SettingsHotkeyConflictHint,
    SettingsCapture,
    SettingsBackend,
    SettingsIncludeCursor,
    SettingsOutputAnnotate,
    SettingsSaveDir,
    SettingsFormat,
    SettingsFilenameTemplate,
    SettingsCopyPathAfterSave,
    SettingsDefaultColor,
    SettingsLineWidth,
    SettingsPinsSystem,
    SettingsDefaultOpacity,
    SettingsPixelBudget,
    SettingsWheelStep,
    SettingsHistoryEnabled,
    SettingsHistoryItems,
    SettingsSave,
    SettingsCancel,
    SettingsInvalidHotkey,

    PinCopy,
    PinSave,
    PinThrough,
    PinRotate,
    PinClose,
}

/// 取当前语言（v1 固定 zh-CN）的文案。
pub const fn tr(key: Key) -> &'static str {
    match key {
        Key::AppName => "Pinframe",
        Key::TrayCapture => "截图",
        Key::TrayPinClipboard => "剪贴板贴图",
        Key::TrayTogglePins => "隐藏/显示贴图",
        Key::TrayHistory => "历史记录（v1.1）",
        Key::TraySettings => "设置",
        Key::TrayExit => "退出",

        Key::NotifyHotkeyTitle => "全局热键未全部生效",
        Key::NotifyHotkeyBody => "请在设置里改键，或先关闭占用该键的程序。",
        Key::NotifyCaptureFailedTitle => "截图失败",
        Key::NotifyCaptureFailedBody => "截图失败。请重试；若持续发生请查看日志。",
        Key::NotifyFullscreenFailedTitle => "全屏截图失败",
        Key::NotifyCaptureBusy => "正在截图，请先完成或取消当前截图。",
        Key::NotifyPinFailedTitle => "无法贴图",
        Key::NotifyNoClipboardImage => "剪贴板里没有图片。",
        Key::NotifyReadClipboardFailed => "读取剪贴板失败。",
        Key::NotifyPinBudget => "贴图数量或总像素超出预算，请先关闭一些贴图。",
        Key::NotifyAutostartFailed => "开机自启设置失败。",
        Key::NotifySaveSettingsFailed => "保存设置失败。",
        Key::NotifyOpenSettingsFailed => "无法打开设置窗口。",
        Key::NotifyHotkeyApplyFailed => "热键未生效，请检查设置。",
        Key::NotifySaveCancelled => "已取消保存。",
        Key::SaveDialogFilter => "Pinframe 截图",

        Key::OverlaySelect => "选择",
        Key::OverlayCopy => "复制",
        Key::OverlaySave => "保存",
        Key::OverlayPin => "贴图",
        Key::OverlayCancel => "取消",
        Key::OverlayWidth => "线宽",
        Key::OverlayRecent => "最近",
        Key::OverlayCopyHint => "复制到剪贴板（Enter / Ctrl+C）",
        Key::OverlaySaveHint => "另存为 PNG/JPG（Ctrl+S）",
        Key::OverlayPinHint => "贴到屏幕（Ctrl+T）",
        Key::OverlayCancelHint => "取消（Esc）",
        Key::OverlayTextPlaceholder => "输入文字…",
        Key::OverlayTextHint => "Enter 完成 · 点空白处提交 · Esc 取消",
        Key::OverlayResetStep => "重置序号",

        Key::ToolRect => "矩形",
        Key::ToolEllipse => "椭圆",
        Key::ToolLine => "直线",
        Key::ToolArrow => "箭头",
        Key::ToolPen => "画笔",
        Key::ToolHighlighter => "荧光笔",
        Key::ToolText => "文字",
        Key::ToolStep => "序号",
        Key::ToolEraser => "橡皮",

        Key::SettingsTitle => "Pinframe 设置",
        Key::SettingsGeneral => "常规",
        Key::SettingsAutostart => "开机自启（当前用户）",
        Key::SettingsSingleInstance => "单实例运行",
        Key::SettingsTheme => "主题",
        Key::SettingsAutostartHint => "自启项写入 HKCU\\...\\Run，取消勾选即删除。",
        Key::SettingsHotkeys => "全局热键",
        Key::SettingsHotkeyCapture => "截图",
        Key::SettingsHotkeyRepeat => "重复上次区域",
        Key::SettingsHotkeyPin => "剪贴板贴图",
        Key::SettingsHotkeyTogglePins => "隐藏/显示贴图",
        Key::SettingsHotkeyFullscreen => "全屏截图",
        Key::SettingsHotkeySettings => "打开设置",
        Key::SettingsHotkeyConflictHint => "冲突时请先在其他软件中释放该键，再点保存。",
        Key::SettingsCapture => "截图",
        Key::SettingsBackend => "抓屏后端",
        Key::SettingsIncludeCursor => "捕获鼠标光标",
        Key::SettingsOutputAnnotate => "输出与标注",
        Key::SettingsSaveDir => "保存目录",
        Key::SettingsFormat => "格式",
        Key::SettingsFilenameTemplate => "文件名模板",
        Key::SettingsCopyPathAfterSave => "保存后复制文件路径",
        Key::SettingsDefaultColor => "默认颜色",
        Key::SettingsLineWidth => "线宽",
        Key::SettingsPinsSystem => "贴图与系统",
        Key::SettingsDefaultOpacity => "默认透明度",
        Key::SettingsPixelBudget => "总像素预算 (MP)",
        Key::SettingsWheelStep => "滚轮步进",
        Key::SettingsHistoryEnabled => "保留截图历史（v1.1）",
        Key::SettingsHistoryItems => "历史条数",
        Key::SettingsSave => "保存",
        Key::SettingsCancel => "取消",
        Key::SettingsInvalidHotkey => "无效热键",

        Key::PinCopy => "复制",
        Key::PinSave => "保存",
        Key::PinThrough => "穿透",
        Key::PinRotate => "旋转",
        Key::PinClose => "关闭",
    }
}

/// 工具名走 key，避免 `annotation.rs` 与 UI 各存一份中文。
pub const fn tool_label(key: Key) -> &'static str {
    tr(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_has_non_empty_text() {
        // 只覆盖有代表性的 key；新增 key 时至少保证 tr 不返回空串。
        for key in [
            Key::AppName,
            Key::TrayCapture,
            Key::OverlayCopy,
            Key::ToolArrow,
            Key::SettingsTitle,
            Key::PinClose,
        ] {
            assert!(!tr(key).is_empty(), "{key:?} 文案为空");
        }
    }
}
