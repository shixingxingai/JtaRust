# 开发期自签名（仅内部测试，不是正式发布签名）
#
# 用途：给本机产出的 pinframe.exe 加一个 CurrentUser 代码签名证书，
# 让内部机器上的 SmartScreen/EDR 至少能看出「签名者稳定」，便于观察误报是否变化。
#
# 注意：
# - 自签名证书默认不受信任，**不能**消除公网用户的 SmartScreen 警告；
# - 正式分发必须换 OV/EV 证书（见 docs/release.md「签名与杀软误报」）；
# - 不建议把自签名产物投给外部用户，否则会训练出「忽略签名警告」的习惯。
#
# 用法：pwsh tools/sign-dev.ps1 -File dist/pinframe-x64.exe

param(
    [Parameter(Mandatory = $true)]
    [string]$File,
    [string]$Subject = "CN=Pinframe Dev"
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $File)) { throw "找不到文件：$File" }

function Find-SignTool {
    if ($env:SIGNTOOL -and (Test-Path $env:SIGNTOOL)) { return $env:SIGNTOOL }
    $roots = @(
        "C:\Program Files (x86)\Windows Kits\10\bin",
        "C:\Program Files\Windows Kits\10\bin"
    )
    $best = $null
    foreach ($root in $roots) {
        if (-not (Test-Path $root)) { continue }
        Get-ChildItem $root -Directory |
            Sort-Object Name -Descending |
            ForEach-Object {
                $candidate = Join-Path $_.FullName "x64\signtool.exe"
                if (-not $best -and (Test-Path $candidate)) { $best = $candidate }
            }
    }
    return $best
}

$signtool = Find-SignTool
if (-not $signtool) { throw "找不到 signtool.exe；安装 Windows SDK 或设置 SIGNTOOL 环境变量。" }

$cert = Get-ChildItem Cert:\CurrentUser\My |
    Where-Object { $_.Subject -eq $Subject -and $_.HasPrivateKey } |
    Sort-Object NotAfter -Descending |
    Select-Object -First 1

if (-not $cert) {
    Write-Host "==> 创建开发用自签名证书：$Subject"
    $cert = New-SelfSignedCertificate `
        -Type CodeSigningCert `
        -Subject $Subject `
        -CertStoreLocation Cert:\CurrentUser\My `
        -NotAfter (Get-Date).AddYears(2)
}

Write-Host "==> 签名：$File"
& $signtool sign /fd sha256 /sha1 $cert.Thumbprint /td sha256 /tr http://timestamp.digicert.com $File
if ($LASTEXITCODE -ne 0) { throw "signtool 签名失败（退出码 $LASTEXITCODE）" }

Write-Warning "这是开发期自签名，证书不受公网信任；正式发布请使用 OV/EV 证书。"
