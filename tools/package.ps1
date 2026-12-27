<#
.SYNOPSIS
  JtaRust 发版打包（规格书 §10.2 / §10.4）。
.DESCRIPTION
  构建 x64/arm64 release、可选 Authenticode 签名、可选 Inno Setup 安装包与 SBOM，
  最后生成 SHA256SUMS。缺少证书或工具时不会失败，而是把该步骤标成 SKIP 并说明原因。
.PARAMETER Version
  写入版本资源的版本号，例如 1.0.0。
.PARAMETER NoSign
  跳过签名（本机开发包）。
.PARAMETER Targets
  要构建的目标，默认 x64 + arm64。
#>
param(
    [string]$Version = "1.5.3",
    [switch]$NoSign,
    [string[]]$Targets = @("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$dist = Join-Path $root "dist"
New-Item -ItemType Directory -Force -Path $dist | Out-Null

$env:JTARUST_VERSION = $Version
$artifacts = @()

foreach ($target in $Targets) {
    Write-Host "==> cargo build --release --target $target"
    & cargo build --manifest-path (Join-Path $root "Cargo.toml") --release --target $target -p jta-rust-app
    if ($LASTEXITCODE -ne 0) { throw "构建 $target 失败" }

    $source = Join-Path $root "target/$target/release/jta-rust.exe"
    if (-not (Test-Path $source)) { throw "找不到产物：$source" }
    $short = if ($target -like "aarch64*") { "arm64" } else { "x64" }
    $destination = Join-Path $dist "JtaRust-$short.exe"
    # 先清掉同名旧产物与历史版本便携包：防止构建/拷贝失败后旧二进制被当成新包上传。
    Remove-Item -LiteralPath $destination -Force -ErrorAction SilentlyContinue
    Get-ChildItem -Path $dist -Filter "JtaRust-*-portable-$short.zip" -File -ErrorAction SilentlyContinue |
        ForEach-Object { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction Stop }
    Copy-Item -Force $source $destination
    if ($Version -match '^\d+\.\d+\.\d+$') {
        $fileVersion = (Get-Item -LiteralPath $destination).VersionInfo.FileVersion
        if ($fileVersion -notlike "$Version.*") {
            throw "版本资源不匹配：期望 $Version，实际 $fileVersion（$destination）"
        }
    }
    $artifacts += $destination

    # 便携版 zip：exe + 许可/隐私文件，解压即用（§10.3）。
    $portable = Join-Path $dist "JtaRust-$Version-portable-$short.zip"
    $portableFiles = @($destination)
    foreach ($legal in @("LICENSE-MIT", "LICENSE-APACHE", "NOTICE", "PRIVACY.md")) {
        $sourceLegal = Join-Path $root $legal
        if (Test-Path $sourceLegal) { $portableFiles += $sourceLegal }
    }
    Compress-Archive -Path $portableFiles -DestinationPath $portable -Force
    $artifacts += $portable
}

if (-not $NoSign) {
    $signtool = $env:SIGNTOOL
    $pfx = $env:JTARUST_PFX
    $password = $env:JTARUST_PFX_PASSWORD
    if ($signtool -and $pfx -and $password -and (Test-Path $signtool)) {
        foreach ($file in $artifacts) {
            & $signtool sign /f $pfx /p $password /fd sha256 /tr http://timestamp.digicert.com /td sha256 $file
            if ($LASTEXITCODE -ne 0) { throw "签名失败：$file" }
        }
    } else {
        Write-Warning "SKIP 签名：需要 SIGNTOOL / JTARUST_PFX / JTARUST_PFX_PASSWORD（见 docs/release.md）。"
    }
} else {
    Write-Warning "SKIP 签名：显式指定了 -NoSign。"
}

$iss = Join-Path $root "installer/JtaRust.iss"
$iscc = $env:ISCC
if (-not $iscc) {
    $iscc = "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"
}
if (Test-Path $iscc) {
    & $iscc "/DAppVersion=$Version" $iss
    if ($LASTEXITCODE -ne 0) {
        # 安装包是可选交付物：编译失败不应阻断便携版/校验和的发布。
        Write-Warning "SKIP 安装包：Inno Setup 编译失败（便携版继续发布）。"
    } else {
        $setup = Get-ChildItem -Path $dist -Filter "JtaRust-setup-$Version.exe" | Select-Object -First 1
        if ($setup) {
            $artifacts += $setup.FullName
            if (-not $NoSign -and $env:SIGNTOOL -and $env:JTARUST_PFX) {
                & $env:SIGNTOOL sign /f $env:JTARUST_PFX /p $env:JTARUST_PFX_PASSWORD /fd sha256 /tr http://timestamp.digicert.com /td sha256 $setup.FullName
            }
        }
    }
} else {
    Write-Warning "SKIP 安装包：找不到 Inno Setup 6（ISCC.exe）。"
}

if (Get-Command cargo-cyclonedx -ErrorAction SilentlyContinue) {
    & cargo cyclonedx --manifest-path (Join-Path $root "Cargo.toml") --all
    if ($LASTEXITCODE -eq 0) {
        $sbom = Join-Path $root "bom.xml"
        if (Test-Path $sbom) {
            Move-Item -Force $sbom (Join-Path $dist "bom.xml")
        } else {
            # 虚拟 workspace 下 cargo-cyclonedx --all 可能按 crate 输出，仓库根没有 bom.xml。
            # 不阻断打包，但不要在 Release 说明里承诺 SBOM。
            Write-Warning "SKIP SBOM：cargo cyclonedx 未在仓库根生成 bom.xml（可能按 crate 输出）。"
        }
    } else {
        Write-Warning "SKIP SBOM：cargo cyclonedx 执行失败。"
    }
} else {
    Write-Warning "SKIP SBOM：cargo cyclonedx 不可用（cargo install cargo-cyclonedx）。"
}

# 第三方许可清单（§11.8）。cargo-about 可用时优先用它；否则用 cargo metadata
# 生成「包名 + 版本 + SPDX」清单，至少让 Release 可审计。
# 每次打包都重新生成：依赖变化后沿用旧清单会让 Release 资产与实际二进制不一致。
$licenseFile = Join-Path $dist "THIRD-PARTY-LICENSES.txt"
Remove-Item -Force $licenseFile -ErrorAction SilentlyContinue
if (Get-Command cargo-about -ErrorAction SilentlyContinue) {
    & cargo about generate about.hbs --output-file $licenseFile
    if ($LASTEXITCODE -ne 0) { Write-Warning "cargo about 生成失败，回退到 cargo metadata 清单。" }
}
if (-not (Test-Path $licenseFile) -or (Get-Item $licenseFile).Length -eq 0) {
    $metadata = & cargo metadata --format-version 1 --manifest-path (Join-Path $root "Cargo.toml") | ConvertFrom-Json
    $lines = foreach ($package in ($metadata.packages | Sort-Object name)) {
        if ($package.name -like "jta-rust-*") { continue }
        "{0} {1} — {2}" -f $package.name, $package.version, ($package.license ?? "UNKNOWN")
    }
    Set-Content -Path $licenseFile -Value $lines -Encoding utf8
}
$artifacts += $licenseFile

$sums = Join-Path $dist "SHA256SUMS.txt"
$lines = foreach ($file in $artifacts) {
    if (Test-Path $file) {
        $hash = (Get-FileHash -Algorithm SHA256 $file).Hash.ToLowerInvariant()
        "$hash  $([System.IO.Path]::GetFileName($file))"
    }
}
# 用 LF 写标准 sha256sum 清单：Windows CRLF 会让 GNU `sha256sum -c` 把 `\r` 当成文件名的一部分。
$sumsText = ($lines -join "`n") + "`n"
[System.IO.File]::WriteAllText($sums, $sumsText, [System.Text.UTF8Encoding]::new($false))
Write-Host "完成：$dist"
Get-Content $sums
# 可选工具缺失（cyclonedx/about）不应让打包脚本以失败退出。
exit 0
