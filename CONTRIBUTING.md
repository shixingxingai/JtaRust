# 贡献指南

## 开发环境

- Rust **1.99.1**——版本由仓库根 [`rust-toolchain.toml`](rust-toolchain.toml) 固定，
  `rustup` 进目录会自动装好（含 `rustfmt` / `clippy` / `llvm-tools-preview` 与 x64、arm64 两个 MSVC target）；
- Windows 10 1809+，x64（本机没有 MSVC 链接器时，见下方「GNU 降级」）；
- `Cargo.toml` 的 `rust-version` 与工具链同值，**不要**随手调低——没有 CI 覆盖过的版本不写进 MSRV。

GNU 降级（仅本机，CI 与发版永远走 MSVC）：

```bash
rustup override set stable-x86_64-pc-windows-gnu   # override 优先于 rust-toolchain.toml
```

GNU 下部分 `windows-sys`（raw-dylib）版本编不过，依赖版本以 CI 的 MSVC 结果为准（规格书 §7.1）。

```bash
cargo build
cargo run -p jta-rust-app
```

## 提交前必须通过

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p jta-rust-xtask -- check-arch
cargo run -p jta-rust-xtask -- check-privacy
```

CI 在 Windows 上跑上述全部，外加 `cargo build --profile ci`、`cargo-deny` 许可证审计，
以及覆盖率门禁（`jta-rust-core` + `jta-rust-platform` ≥70% 行覆盖）。

## 架构边界（硬性）

`check-arch` 会阻断以下情况：

- `jta-rust-core` / `jta-rust-ui` 出现 `windows::`、`HWND`、`VK_`、`objc2`、`%APPDATA%`；
- `cfg(target_os)` 出现在 `jta-rust-win` / `jta-rust-app` 之外。

新增平台相关代码请放在 `jta-rust-win`，通过 `jta-rust-platform` 的 trait 暴露。
理由见规格书 §15：v2 要加 macOS，边界一旦破了就得重写。

## 新增依赖

1. 许可证必须是 MIT / Apache-2.0 / BSD / ISC / Zlib 等宽松许可；
2. 不得引入 GPL / AGPL / SSPL；
3. PR 中说明用途与替代方案；
4. CI 的 `cargo-deny` 必须通过。

## 提交签名（DCO）

本项目使用 [Developer Certificate of Origin 1.1](https://developercertificate.org/)，
不使用 CLA。每次提交请签名：

```bash
git commit -s -m "feat: ..."
```

签名表示你有权提交该代码并同意以本项目许可证发布。**不要**提交来源不明的代码、
反编译产物或竞品资源（图标、文案、翻译）。

## 代码风格

- `cargo fmt` 为准，不讨论格式；
- 注释写「为什么」，不写「是什么」；
- 公开 API 用 `///` 文档注释，中文即可；
- 错误信息面向用户时可读，面向日志时带上下文。

## PR 描述

请包含：动机、改动范围、验证方式、截图（UI 变更）、以及对架构边界的影响。
仓库提供了 PR 模板，提交时按模板勾选门禁与 DCO 即可。

## 行为准则

参与本项目的 Issue、PR 与讨论，即表示同意遵守 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。
遇到骚扰或不当行为，请按该文档的私密渠道联系维护者。
