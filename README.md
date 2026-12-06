<p align="center">
  <img src="assets/screenshots/hero.png" alt="Pinframe：Rust 实现的 Windows 截图 + 贴图工具" width="100%">
</p>

<h1 align="center">Pinframe</h1>

<p align="center">
  <strong>Windows 截图 + 贴图工具</strong>：<kbd>F1</kbd> 框选标注，<kbd>F3</kbd> 把图片钉在屏幕上。<br>
  以 Rust 实现，本地运行，不联网、不登录、可便携。
</p>

<p align="center">
  <img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue" alt="License">
  <img src="https://img.shields.io/badge/platform-Windows%2010%2B-0078D4" alt="Platform">
  <img src="https://img.shields.io/badge/rust-1.99.1-orange" alt="Rust">
  <img src="https://img.shields.io/badge/network-none-brightgreen" alt="No network">
</p>

**Pinframe** is a Rust-powered screenshot and pin-to-screen utility for Windows.
Freeze the screen with `F1`, annotate, and copy; pin clipboard images with `F3`.
No account, no telemetry, no network access. Portable build available.

> 当前发布：**0.2.0**（2026-12-06）。规格书修订 v0.6，变更见 [CHANGELOG.md](CHANGELOG.md)。

## 为什么是 Pinframe

- **一条链路完成**：冻结屏幕 → 框选 → 标注 → 复制 / 另存 / 贴图，不用来回切工具；
- **9 种标注**：矩形、椭圆、箭头、直线、画笔、荧光笔、文字、序号、橡皮擦，支持撤销/重做与二次编辑；
- **贴图是核心**：拖动、缩放、透明度、阴影、旋转、鼠标穿透、多张管理，位置可记忆；
- **本地优先**：不发起任何网络请求，没有账号、遥测和自动更新，配置与日志都在本机；
- **便携**：解压即用；`portable.flag` 可让配置与日志跟随 exe。

## 下载与安装

1. 打开仓库的 [Releases](../../releases/latest) 页面；
2. 下载 `Pinframe-<版本>-portable-x64.zip`；
3. **解压到任意目录**，双击 `pinframe.exe`；
4. 程序没有主窗口，会常驻系统托盘。图标可能在 `^` 折叠区。

> 当前 Release **未做代码签名**，SmartScreen 可能提示"未知发布者"。
> 可在 Release 页面核对 `SHA256SUMS.txt`，或从源码自行构建。

系统要求：Windows 10 1809+ / Windows 11，x64。
便携模式：在 exe 同目录放一个空文件 `portable.flag`，配置与日志改存 exe 目录。

## 30 秒上手

1. 按 `F1`：屏幕冻结，拖拽框选；
2. 按 `E` 选箭头（或 `Q/W/R/T/Y/U/I/0` 选其他工具），在选区内拖拽绘制；
3. 按 `Enter` 复制；`Ctrl+S` 另存；`Ctrl+T` 贴到屏幕；
4. 复制任意图片后按 `F3`，把图片钉在屏幕上；滚轮缩放、`Ctrl+滚轮` 调透明度；
5. 托盘菜单或 `Ctrl+Shift+S` 打开设置。退出也用托盘菜单。

完整教程（安装、截图、标注、贴图、设置、命令行、FAQ）见
**[docs/user-guide.md](docs/user-guide.md)**。

## 默认热键

| 快捷键 | 功能 |
| --- | --- |
| `F1` | 开始截图 |
| `Shift+F1` | 重复上次区域 |
| `F3` | 剪贴板图片贴到屏幕 |
| `Ctrl+Shift+F3` | 隐藏/显示所有贴图 |
| `Ctrl+Shift+A` | 截取光标所在显示器 |
| `Ctrl+Shift+S` | 打开设置 |

覆盖层内：`Q/W/E/R/T/Y/U/I/0` 切换工具，`Enter`/`Ctrl+C` 复制，`Ctrl+S` 另存，
`Ctrl+T` 贴图，`Ctrl+Z`/`Ctrl+Y` 撤销/重做，`Esc` 分层回退。
完整速查表见 [使用教程 §8](docs/user-guide.md#8-热键速查)。

## 功能一览

| 模块 | 能力 |
| --- | --- |
| 截图 | 冻结帧、窗口悬停选择、8 控制点选区、放大镜/坐标/色值、多显示器与高 DPI |
| 标注 | 9 工具、12 色面板、最近颜色、线宽 1–20、文字 IME、序号、撤销/重做、移动/缩放/删除 |
| 输出 | 剪贴板（PNG + DIB 双格式）、PNG/JPG 另存、文件名模板、保存后复制路径 |
| 贴图 | 拖动、缩放 10%–800%、透明度、阴影、90° 旋转、穿透、多张、位置记忆、像素预算 |
| 系统 | 托盘菜单、6 个可改全局热键、单实例转发、开机自启、便携模式、命令行 |
| 可靠性 | 覆盖层预创建、4K 分块上传、设备丢失重建、渲染 panic 隔离 |

## 文档

| 文档 | 内容 |
| --- | --- |
| [使用教程](docs/user-guide.md) | 面向用户：安装、截图、标注、贴图、设置、命令行、FAQ |
| [开发规格书](docs/spec.md) | 需求、坐标/DPI 模型、架构、模块设计、测试计划 |
| [发版说明](docs/release.md) | 打包、签名、人工验证矩阵、GitHub 上线清单 |
| [变更日志](CHANGELOG.md) | 版本变更记录 |
| [验证报告 v0.6](docs/verification-report-v0.6.md) | 托盘 / 箭头 / 设置首帧修复的验证证据 |
| [隐私说明](PRIVACY.md) | 数据与日志、零网络承诺 |
| [安全策略](SECURITY.md) | 漏洞报告渠道与响应时限 |
| [贡献指南](CONTRIBUTING.md) | 开发环境、架构边界、DCO 签名 |
| [商标说明](TRADEMARKS.md) | 名称与图标的使用边界 |

## 从源码构建

要求：Windows 10 1809+、MSVC Build Tools、Rust（版本由 `rust-toolchain.toml` 固定为 1.99.1，
`rustup` 会自动安装）。

```powershell
# 开发运行
cargo build
cargo run -p pinframe-app

# release 打包（建议 pwsh 7）
.\tools\package.ps1 -Version 0.2.0 -NoSign -Targets x86_64-pc-windows-msvc
```

产物在 `dist\`：`pinframe-x64.exe`、`Pinframe-0.2.0-portable-x64.zip`、`SHA256SUMS.txt`。

提交前门禁：

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p pinframe-xtask -- check-arch
cargo run -p pinframe-xtask -- check-privacy
```

> 本机没有 MSVC 链接器时，可临时 `rustup override set stable-x86_64-pc-windows-gnu`。
> GNU 下部分 `windows-sys` 版本编不过，依赖与发布以 CI 的 MSVC 结果为准。

## 项目结构

```text
crates/
  pinframe-core/       几何、标注图元、撤销、像素效果、导出（纯逻辑，可单测）
  pinframe-platform/   平台 trait：捕获、剪贴板、热键、托盘、单实例、窗口扩展
  pinframe-win/        Windows 实现（WGC/GDI、剪贴板、热键、托盘、单实例、窗口样式）
  pinframe-ui/         覆盖层 / 贴图 / 设置窗口（wgpu + egui）
  pinframe-app/        配置、日志、系统装配、状态与动作分发
  pinframe-xtask/      check-arch / check-privacy 等仓库检查
docs/                  使用教程、规格书、发版说明、验证报告
installer/             Inno Setup 6 安装包脚本
tools/                 构建 / 签名 / 图标脚本
```

技术栈：Rust 1.99.1（MSVC）、winit 0.30、wgpu 24、egui 0.31、Windows Graphics Capture /
GDI、`windows-sys 0.52`。`pinframe-core` 与 `pinframe-ui` 不依赖平台 API，
`check-arch` 会在 CI 里强制这条边界（规格书 §15）。

## 项目状态与已知限制

- ✅ 截图、标注、贴图、托盘、热键、设置、命令行已完成；
- ⚠️ Release 未签名，SmartScreen 可能提示未知发布者；
- ⚠️ x64 是当前主要验证目标；arm64 构建已配置，需在 CI/真机补充验证；
- ⚠️ 4K 三屏、混合 DPI、RDP、Intel 核显透明窗仍需人工矩阵补测；
- ⏳ 历史记录功能为 v1.1 规划，当前托盘菜单中灰显。

详细进度与验收记录见 [规格书 §14](docs/spec.md) 与
[acceptance-audit.md](docs/acceptance-audit.md)。

## 贡献

- 使用 [Developer Certificate of Origin](https://developercertificate.org/)（DCO），
  不需要 CLA；提交请使用 `git commit -s` 签名；
- 新增依赖须为 MIT / Apache-2.0 / BSD / ISC 等宽松许可，并说明用途；
- 平台相关代码只能放在 `pinframe-win`，通过 `pinframe-platform` 的 trait 暴露；
- 提交前跑通上面的全部门禁。

具体流程见 [CONTRIBUTING.md](CONTRIBUTING.md)；参与即表示同意遵守
[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。使用问题请先查教程与 FAQ；
Bug 和建议请按 Issue 模板提交。安全问题请按 [SECURITY.md](SECURITY.md) 私密报告。

## 许可证

代码以 **MIT OR Apache-2.0** 双许可发布，任选其一：

- [LICENSE-MIT](LICENSE-MIT)
- [LICENSE-APACHE](LICENSE-APACHE)

名称与图标不在代码许可范围内，衍生分发须改名换图标，见 [TRADEMARKS.md](TRADEMARKS.md)。

## 与 Snipaste 的关系

本项目在交互上参考了同类工具的通用做法，但代码、界面、图标、文案均为独立实现，
与 Snipaste 官方无任何关联，也未获得其背书。

---

如果 Pinframe 对你有帮助，欢迎点一个 Star；问题和建议请提
[Issue](../../issues)。
