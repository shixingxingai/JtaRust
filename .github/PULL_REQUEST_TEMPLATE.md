## 变更说明

<!-- 这个 PR 解决了什么问题？为什么这样改？ -->

## 关联 Issue

<!-- 例：Closes #123 -->

## 变更类型

- [ ] 修复
- [ ] 新功能
- [ ] 重构 / 性能
- [ ] 文档
- [ ] CI / 构建

## 验证

请在提交前勾选已执行的检查：

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `cargo run -p framepin-xtask -- check-arch`
- [ ] `cargo run -p framepin-xtask -- check-privacy`
- [ ] 涉及 UI/交互时已手动验证，并在下方附截图或录屏

手动验证步骤 / 结果：

```text
（在这里补充）
```

## 检查清单

- [ ] 平台相关代码只出现在 `framepin-win` / `framepin-app`，通过 `framepin-platform` 暴露
- [ ] 新增依赖为宽松许可，并在 PR 中说明用途与替代方案
- [ ] 没有引入网络请求、遥测或后台剪贴板轮询
- [ ] 提交已使用 `git commit -s` 做 DCO 签名
- [ ] 文档（使用教程 / 规格书 / CHANGELOG）已同步更新（如需要）

## 截图（UI 变更必填）

<!-- 可直接拖入图片 -->
