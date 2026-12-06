# Pinframe

以 Rust 为基础的截图 + 贴图工具。按 F1 框选、标注、复制；按 F3 把图片钉在屏幕上，可拖动、缩放、调透明度、鼠标穿透。

> 当前处于 **v0.5（P0/P1 完成度修复）**：E/R 键位、Esc 层级、单实例 CLI、便携模式、
> 剪贴板多格式读取、后端复用/覆盖层预创建/4K 分块、设备恢复、i18n key、文件对话框、
> 贴图 monitor_id/阴影/滤镜均已落地，详见 [`docs/spec.md`](docs/spec.md) §18。
> 4K/双屏/RDP/中文 IME 真人验证、签名、Inno 安装包、SBOM、arm64 与黄金图/criterion
> 仍需在具备条件的环境补齐，见 [`docs/release.md`](docs/release.md)。

## 状态

| 模块 | 状态 |
| --- | --- |
| workspace / CI / 架构检查 | ✅ M0 |
| 空窗口 + 多显示器信息日志 | ✅ M0 |
| 几何类型（物理像素 Point/Size/Rect + 12 单测） | ✅ M0 |
| 配置读写（含损坏备份与迁移钩子） | ✅ M1（v2 字段齐全） |
| 日志（按天轮转 + 7 天清理） | ✅ M0 |
| 平台 trait 目标形态（`Arc<[u8]>` / 异步捕获 / `Pointer`） | ✅ M1（部分） |
| 显示器枚举 + 虚拟桌面几何 | ✅ M1（部分） |
| WGC 逐屏抓取 + 拼接（主路径，热路径 20~25 ms） | ✅ M1 |
| GDI 截屏降级 + 自适应切换 | ✅ M1 |
| 剪贴板 `CF_DIBV5` + 异步 PNG 双格式 | ✅ M1 |
| 命令行 `--capture` / `--capture-full` / `--probe` | ✅ M1（部分） |
| S0 spike：WGC 实测 | ✅ 热路径 9.5 ms（1440p） |
| S0 spike：Intel 核显透明窗 / 中文 IME | ⬜ 本机无法验证（见 `docs/s0-spike.md`） |
| 覆盖层：wgpu + egui（压暗/选区/准星/放大镜/尺寸标签/色值/工具栏） | ✅ M2 |
| 另存 PNG / JPG（目录 / 模板 / 质量） | ✅ M2 |
| 工具链固定（`rust-toolchain.toml`） | ✅ M0 |
| CI 门禁（fmt / clippy / test / arch / privacy / 覆盖率 / deny） | ✅ M0 |
| 覆盖层预创建（§9.1） | ⬜ M1（2560×1440@125% 实测热键→首帧 89–91 ms，已低于 120 ms；4K/三屏仍需预创建） |
| 标注引擎（9 工具 / 撤销重做 / 文字 IME / CPU 导出） | ✅ M3（方向/平滑/选中缩放/12 色/二次编辑已补；黄金图双路径待补；马赛克/模糊已移除） |
| 贴图窗口（拖动 / 缩放 / 透明度 / 旋转 / 穿透 / 位置记忆 / 像素预算） | ✅ M4（NOACTIVATE/热区/旋转/阴影/层级已补；Intel 核显透明窗未验证） |
| 热键、托盘、单实例、自启、设置、AttachConsole | ✅ M5（真实冲突提示待 CI 验证） |
| 资源嵌入 / 签名脚本 / Inno Setup / SBOM / Release 流水线 | ✅ M6（证书与工具需外部提供） |
| macOS | ⬜ v2（设计见规格书附录 C） |

## 构建与运行

```bash
cargo build
cargo run -p pinframe-app
```

启动后没有主窗口，常驻托盘；`Esc` 只关闭当前截图覆盖层/设置窗口，不会退出后台，退出用托盘菜单「退出」。

托盘常驻在任务栏右下角（可能收在 `^` 折叠区）：**左键或右键图标都会打开同一个菜单**，包含截图、剪贴板贴图、隐藏/显示贴图、设置、退出。左键不再直接开始截图，避免 Windows 11 溢出区吞掉右键事件后进不去设置；截图也可以继续用全局热键。

命令行模式（不建窗口，跑完即退）：

```bash
cargo run -p pinframe-app -- --capture        # 冻结屏幕 + 选区覆盖层（Enter/双击复制，Ctrl+S 另存，Esc/右键取消）
cargo run -p pinframe-app -- --probe          # 显示器/抓取偏好 + 冷/热两次抓屏耗时 + 剪贴板自检
cargo run -p pinframe-win --example wgc_spike # S0：WGC 首帧/读回耗时实测
cargo run -p pinframe-app -- --capture-full   # 截当前显示器并复制到剪贴板
cargo run -p pinframe-app -- --pin <file>     # 把本地 PNG/JPG 贴到屏幕
cargo run -p pinframe-app -- --version
cargo run -p pinframe-app -- --help
```

> release 版是 windows 子系统，控制台输出要到 M5 用 `AttachConsole` 接管后才可见；
> 功能本身照常执行，摘要也会写进日志。

> **工具链**：由 [`rust-toolchain.toml`](rust-toolchain.toml) 固定在 **1.99.1**
> （含 `rustfmt` / `clippy` / `llvm-tools-preview` 与 x64、arm64 两个 MSVC target）。
> `Cargo.toml` 的 `rust-version` 与它同值——没有 CI 覆盖过的更低版本不往里写。
>
> CI 与发版走 **MSVC**。本机若没装 MSVC Build Tools，可
> `rustup override set stable-x86_64-pc-windows-gnu` 降级到 GNU（Rust 自带链接器，无需 MinGW）；
> **override 优先于工具链文件**，只影响本机。GNU 下部分 `windows-sys`（raw-dylib）版本编不过，
> 所以依赖版本只认 CI 的 MSVC 结果（规格书 §7.1 / §10.2）。
>
> 依赖两套 Windows 绑定：Win32 用 `windows-sys` 0.52，WGC（WinRT）用 `windows` 0.61。
> 两者都只在 `pinframe-win` 内部，`pinframe-platform` 的 trait 边界不变。
>
> 覆盖层渲染用 `wgpu 24` + `egui 0.31`（`egui-winit` / `egui-wgpu`）。egui 自带字体不含中文，
> 目前读系统 `SimHei`（`pinframe-win::system_cjk_font`）；`assets/` 内嵌 Noto Sans SC 仍待 M3。

## 检查

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p pinframe-xtask -- check-arch
cargo run -p pinframe-xtask -- check-privacy
cargo build -p pinframe-app --profile ci
```

`check-arch` 落实规格书 §15 的平台边界：`pinframe-core` / `pinframe-ui` 里不允许出现
`windows::`、`HWND`、`VK_`、`objc2`、`%APPDATA%`，`cfg(target_os)` 只允许在
`pinframe-win` 与 `pinframe-app`。

`check-privacy` 守住 [`PRIVACY.md`](PRIVACY.md) 的承诺：`Cargo.lock` 里出现 HTTP 客户端 /
更新器 / 遥测 SDK 即失败，`PRIVACY.md` 丢掉 `Win+V` 或 `7 天` 这两处关键披露也失败。

覆盖率门禁只在 CI 的第二条流水线跑（`pinframe-core` + `pinframe-platform` ≥70% 行覆盖），
本机需要 `cargo install cargo-llvm-cov` 与 `rustup component add llvm-tools-preview`，命令同 CI：

```bash
cargo llvm-cov -p pinframe-core -p pinframe-platform --fail-under-lines 70
```

## 目录

```
crates/
  pinframe-core/       几何、标注图元、撤销、像素效果、导出（纯逻辑，可单测）
  pinframe-platform/   平台 trait：捕获、剪贴板、热键、托盘、单实例、窗口扩展
  pinframe-win/        Windows 实现（WGC/GDI、剪贴板、热键、托盘、单实例、窗口样式）
  pinframe-ui/         覆盖层 / 贴图 / 设置窗口（wgpu + egui）
  pinframe-app/        配置、日志、系统装配、状态与动作分发
  pinframe-xtask/      check-arch / check-privacy 等仓库检查
installer/
  Pinframe.iss         Inno Setup 6 安装包脚本
tools/
  package.ps1          构建 / 签名 / 安装包 / SBOM / 校验和
docs/
  spec.md              开发规格书
  release.md           发版流程与未验证项
```

## 数据位置

- 配置：`%APPDATA%\Pinframe\config.toml`（`config_version = 2`，老版本首次加载会自动补键）
- 日志：`%LOCALAPPDATA%\Pinframe\logs\`（按天轮转，保留 7 天）
- 便携模式：exe 同目录放 `portable.flag`，配置与日志改存 exe 目录；不写 `%APPDATA%`

抓取后端可在配置里强制：`[capture] backend = "auto" | "wgc" | "gdi"`，阈值 `wgc_slow_threshold_ms = 90`。

本程序**不发起任何网络请求**，详见 [`PRIVACY.md`](PRIVACY.md)。

## 许可证

代码以 **MIT OR Apache-2.0** 双许可发布，任选其一。

名称与图标不在代码许可范围内，衍生分发须改名换图标，见 [`TRADEMARKS.md`](TRADEMARKS.md)。

贡献请先读 [`CONTRIBUTING.md`](CONTRIBUTING.md)（使用 DCO，不需要 CLA）。

## 与 Snipaste 的关系

本项目在交互上参考了同类工具的通用做法，但代码、界面、图标、文案均为独立实现，
与 Snipaste 官方无任何关联，也未获得其背书。
