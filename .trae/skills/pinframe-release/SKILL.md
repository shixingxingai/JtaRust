---
name: pinframe-release
description: Bump Pinframe version, build and verify the release package, and optionally tag and push. Use when asked to release, package, or bump the version. Do not use for routine code changes.
---

# Pinframe Release

Run from the repository root on Windows with PowerShell 7. Follow the steps in order; do not skip verification.

If `cargo` is not on PATH, prepend `$env:USERPROFILE\.cargo\bin` before any cargo command.

## 1. Choose the version

Use Semantic Versioning:

- **Patch** (`x.y.z+1`): packaging rebuilds or fixes with no behavior change.
- **Minor** (`x.y+1.0`): backwards-compatible features or optimizations. This is the normal case.
- **Major** (`x+1.0.0`): breaking changes.

Record the old and new versions before editing.

## 2. Update version references

Update every location:

- `Cargo.toml`: `[workspace.package] version` and all four `pinframe-*` entries in `[workspace.dependencies]`.
- `Cargo.lock`: run `cargo metadata --format-version 1 --no-deps` to refresh, or let the first build update it.
- `README.md`: current release line, packaging command, and portable zip filename.
- `USAGE.md`: packaging command.
- `PRIVACY.md`: current version line.
- `installer/Pinframe.iss`: `#define AppVersion`.
- `tools/package.ps1`: default `$Version`.

Keep historical version references in `CHANGELOG.md` unchanged.

## 3. Update CHANGELOG

Move real `修复` / `优化` / `新增` entries from `[Unreleased]` into a new `## [x.y.z] - YYYY-MM-DD` section. Leave only future plans under `[Unreleased]`. Update the compare and release links at the bottom.

## 4. Clean old outputs and cache

Delete the previous release artifacts in `dist`:

- `pinframe-x64.exe`
- `Pinframe-<old>-portable-x64.zip`
- `SHA256SUMS.txt`
- `THIRD-PARTY-LICENSES.txt`

Leave test screenshots or other non-build files alone. Then run:

```powershell
cargo clean
```

## 5. Build and package

Ensure cargo is on PATH, then run the x64-only release package:

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
.\tools\package.ps1 -Version <version> -NoSign -Targets x86_64-pc-windows-msvc
```

Expected SKIP warnings do not fail the build:

- signing because `-NoSign`
- Inno Setup when `ISCC.exe` is unavailable
- SBOM when `cargo-cyclonedx` is unavailable

Do not use the default x64 + arm64 target locally unless the arm64 toolchain has been verified.

## 6. Verify the artifacts

Run the bundled verifier:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File ".trae\skills\pinframe-release\scripts\verify-package.ps1" -Version <version> -GuiSmoke
```

It checks the expected files, `SHA256SUMS.txt`, exe version resources, zip structure, extracted payload hash, `--version` exit code, and a 5-second GUI smoke test. A full pass prints `verify-package: all checks passed`.

## 7. Commit, tag, and push only when asked

```powershell
git add CHANGELOG.md Cargo.lock Cargo.toml PRIVACY.md README.md USAGE.md installer/Pinframe.iss tools/package.ps1
git commit -m "chore: 发布 <version> 版本，更新版本号与变更日志"
git tag -a "v<version>" -m "Pinframe <version>"
git push origin main --follow-tags
```

Rules:

- Never push without explicit user approval.
- Do not force push or bypass hooks.
- The main branch ruleset requires a PR and Code Owner review; the repository owner may bypass it, and GitHub will report the bypass during push.
- Pushing a `v*` tag triggers `.github/workflows/release.yml`, which runs gates, audit, coverage, x64 packaging, and creates a **draft** Release. Inspect the assets and publish the draft manually.

## Quick checklist

- [ ] Version chosen and all references updated
- [ ] CHANGELOG section archived and links updated
- [ ] Old dist artifacts removed, `cargo clean` completed
- [ ] `package.ps1` finished without errors
- [ ] `verify-package.ps1` passed
- [ ] User approved commit, tag, and push
