# 贡献指南

## 开发环境

- Rust 1.99.1（`rustup toolchain install 1.99.1`）
- Windows 10 1809+，x64
- 推荐 MSVC 工具链；本机若只有 GNU 工具链，M0 阶段同样可以构建

```bash
cargo build
cargo run -p pinframe-app
```

## 提交前必须通过

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p pinframe-xtask -- check-arch
```

CI 会在 Windows 上跑同样的四步，外加 `cargo-deny` 许可证审计。

## 架构边界（硬性）

`check-arch` 会阻断以下情况：

- `pinframe-core` / `pinframe-ui` 出现 `windows::`、`HWND`、`VK_`、`objc2`、`%APPDATA%`；
- `cfg(target_os)` 出现在 `pinframe-win` / `pinframe-app` 之外。

新增平台相关代码请放在 `pinframe-win`，通过 `pinframe-platform` 的 trait 暴露。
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
