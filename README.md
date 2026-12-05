# Pinframe

以 Rust 为基础的截图 + 贴图工具。按 F1 框选、标注、复制；按 F3 把图片钉在屏幕上，可拖动、缩放、调透明度、鼠标穿透。

> 当前处于 **M0（骨架）**。窗口能起来，配置与日志能跑通，截图/贴图尚未实现。
> 规格书见 [`docs/spec.md`](docs/spec.md)。

## 状态

| 模块 | 状态 |
| --- | --- |
| workspace / CI / 架构检查 | ✅ M0 |
| 空窗口 + 多显示器信息日志 | ✅ M0 |
| 几何类型（物理像素 Point/Size/Rect + 8 单测） | ✅ M0 |
| 配置读写（含损坏备份与迁移钩子） | ✅ M0（字段未补齐，见规格书 §9.6） |
| 日志（按天轮转） | ✅ M0（7 天清理待补） |
| 平台 trait 骨架 | ⚠️ M0（M1 按规格书 §7.3 改造） |
| `rust-toolchain.toml` | ⬜ M1 |
| 屏幕捕获（WGC / GDI） | ⬜ M1 |
| 选区、放大镜、标注 | ⬜ M2–M3 |
| 贴图窗口 | ⬜ M4 |
| 热键、托盘、设置 | ⬜ M5 |
| 签名与安装包 | ⬜ M6 |
| macOS | ⬜ v2（设计见规格书附录 C） |

## 构建与运行

```bash
cargo build
cargo run -p pinframe-app
```

按 `Esc` 或关闭窗口退出。

> 需要 Rust 1.99.1。仓库不强制工具链：CI 用 windows-latest 默认的 MSVC；本机若未装
> MSVC Build Tools，可 `rustup override set stable-x86_64-pc-windows-gnu` 固定到 GNU
> 工具链（Rust 自带链接器，无需额外 MinGW）。正式分发前建议切回 MSVC。

## 检查

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p pinframe-xtask -- check-arch
```

`check-arch` 落实规格书 §15 的平台边界：`pinframe-core` / `pinframe-ui` 里不允许出现
`windows::`、`HWND`、`VK_`、`objc2`、`%APPDATA%`，`cfg(target_os)` 只允许在
`pinframe-win` 与 `pinframe-app`。

## 目录

```
crates/
  pinframe-core/       几何、图元、撤销、导出（纯逻辑，可单测）
  pinframe-platform/   平台 trait：捕获、剪贴板、热键、自启、窗口扩展
  pinframe-win/        Windows 实现（M0 为骨架）
  pinframe-ui/         窗口与渲染
  pinframe-app/        配置、日志、装配
  pinframe-xtask/      check-arch 等仓库检查
docs/
  spec.md              开发规格书
```

## 数据位置

- 配置：`%APPDATA%\Pinframe\config.toml`
- 日志：`%LOCALAPPDATA%\Pinframe\logs\`

本程序**不发起任何网络请求**，详见 [`PRIVACY.md`](PRIVACY.md)。

## 许可证

代码以 **MIT OR Apache-2.0** 双许可发布，任选其一。

名称与图标不在代码许可范围内，衍生分发须改名换图标，见 [`TRADEMARKS.md`](TRADEMARKS.md)。

贡献请先读 [`CONTRIBUTING.md`](CONTRIBUTING.md)（使用 DCO，不需要 CLA）。

## 与 Snipaste 的关系

本项目在交互上参考了同类工具的通用做法，但代码、界面、图标、文案均为独立实现，
与 Snipaste 官方无任何关联，也未获得其背书。
