<#
.SYNOPSIS
  Generate FramePin's app icon (fresh / minimal mint + teal) as SVG preview, PNG and multi-size ICO.
.DESCRIPTION
  Draws each size from the same normalized 256-unit geometry instead of downscaling one bitmap,
  so 16 px and 20 px stay crisp. Output:
    assets/icons/app.svg   (hand-maintained vector source)
    assets/icons/app.png   (512 px store/readme preview)
    assets/icons/app.ico   (16/20/24/32/40/48/64/128/256, PNG-compressed entries)
  The .ico is embedded into framepin.exe by crates/framepin-app/build.rs.
#>
param(
    [string]$Root = (Split-Path -Parent $PSScriptRoot)
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

$iconDir = Join-Path $Root "assets/icons"
New-Item -ItemType Directory -Force -Path $iconDir | Out-Null

$Teal = [System.Drawing.ColorTranslator]::FromHtml("#0FB5A0")
$MintTop = [System.Drawing.ColorTranslator]::FromHtml("#F7FFFC")
$MintBottom = [System.Drawing.ColorTranslator]::FromHtml("#D5F3E8")

function New-RoundedPath {
    param([single]$X, [single]$Y, [single]$W, [single]$H, [single]$R)
    $path = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $d = [single]([Math]::Min($R * 2, [Math]::Min($W, $H)))
    if ($d -le 0) {
        $path.AddRectangle([System.Drawing.RectangleF]::new($X, $Y, $W, $H))
        return $path
    }
    $path.AddArc($X, $Y, $d, $d, 180, 90)
    $path.AddArc($X + $W - $d, $Y, $d, $d, 270, 90)
    $path.AddArc($X + $W - $d, $Y + $H - $d, $d, $d, 0, 90)
    $path.AddArc($X, $Y + $H - $d, $d, $d, 90, 90)
    $path.CloseFigure()
    return $path
}

function New-IconBitmap {
    param([int]$Size)

    $u = $Size / 256.0
    $bmp = [System.Drawing.Bitmap]::new(
        $Size, $Size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb
    )
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)

    # 1. 薄荷渐变圆角底（清新、留白）
    $bg = New-RoundedPath 0 0 $Size $Size (58 * $u)
    $rect = [System.Drawing.RectangleF]::new(0, 0, $Size, $Size)
    $brush = [System.Drawing.Drawing2D.LinearGradientBrush]::new(
        $rect, $MintTop, $MintBottom, 55.0
    )
    $g.FillPath($brush, $bg)

    # 2. 四角取景框（简洁，避免整圈边框在小尺寸发糊）
    $stroke = [single][Math]::Max(1.0, 15 * $u)
    $pen = [System.Drawing.Pen]::new($Teal, $stroke)
    $pen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round
    $pen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $pen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $inset = 44 * $u
    $arm = 46 * $u
    $left = [single]$inset
    $top = [single]$inset
    $right = [single]($Size - $inset)
    $bottom = [single]($Size - $inset)
    $corner = [single]($inset + $arm)

    $g.DrawLines($pen, [System.Drawing.PointF[]]@(
        [System.Drawing.PointF]::new($left, $corner),
        [System.Drawing.PointF]::new($left, $top),
        [System.Drawing.PointF]::new($corner, $top)
    ))
    $g.DrawLines($pen, [System.Drawing.PointF[]]@(
        [System.Drawing.PointF]::new($right - $arm, $top),
        [System.Drawing.PointF]::new($right, $top),
        [System.Drawing.PointF]::new($right, $corner)
    ))
    $g.DrawLines($pen, [System.Drawing.PointF[]]@(
        [System.Drawing.PointF]::new($right, $bottom - $arm),
        [System.Drawing.PointF]::new($right, $bottom),
        [System.Drawing.PointF]::new($right - $arm, $bottom)
    ))
    $g.DrawLines($pen, [System.Drawing.PointF[]]@(
        [System.Drawing.PointF]::new($left + $arm, $bottom),
        [System.Drawing.PointF]::new($left, $bottom),
        [System.Drawing.PointF]::new($left, $bottom - $arm)
    ))

    # 3. 中心圆点：截图/取景焦点
    $radius = [single][Math]::Max(1.6, 23 * $u)
    $dot = [System.Drawing.RectangleF]::new(
        [single](128 * $u - $radius),
        [single](128 * $u - $radius),
        [single]($radius * 2),
        [single]($radius * 2)
    )
    $g.FillEllipse([System.Drawing.SolidBrush]::new($Teal), $dot)

    # 4. 左上高光：让图标有轻微呼吸感，16 px 下自然消失
    if ($Size -ge 32) {
        $glowRadius = [single](7 * $u)
        $glow = [System.Drawing.RectangleF]::new(
            [single](128 * $u - $glowRadius),
            [single](128 * $u - $glowRadius),
            [single]($glowRadius * 2),
            [single]($glowRadius * 2)
        )
        $g.FillEllipse(
            [System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(110, 255, 255, 255)),
            $glow
        )
    }

    $g.Dispose()
    return $bmp
}

$sizes = @(16, 20, 24, 32, 40, 48, 64, 128, 256)
$pngBytes = [System.Collections.Generic.List[byte[]]]::new()
$bitmaps = @()

foreach ($size in $sizes) {
    $bmp = New-IconBitmap $size
    $bitmaps += $bmp
    $ms = [System.IO.MemoryStream]::new()
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $pngBytes.Add($ms.ToArray())
    $ms.Dispose()
}

# app.png：512 px 预览图（不参与 ICO）
$preview = [System.Drawing.Bitmap]::new(
    512, 512, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb
)
$pg = [System.Drawing.Graphics]::FromImage($preview)
$pg.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
$pg.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
$pg.Clear([System.Drawing.Color]::Transparent)
$pg.DrawImage($bitmaps[$bitmaps.Count - 1], 0, 0, 512, 512)
$pg.Dispose()
$preview.Save((Join-Path $iconDir "app.png"), [System.Drawing.Imaging.ImageFormat]::Png)
$preview.Dispose()

# ICO：6 字节头 + 16 字节目录项 + 每张 PNG 数据
$icoPath = Join-Path $iconDir "app.ico"
$offset = 6 + (16 * $sizes.Count)
$stream = [System.IO.File]::Create($icoPath)
$writer = [System.IO.BinaryWriter]::new($stream)
$writer.Write([uint16]0)
$writer.Write([uint16]1)
$writer.Write([uint16]$sizes.Count)
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $size = $sizes[$i]
    $writer.Write([byte]($(if ($size -ge 256) { 0 } else { $size })))
    $writer.Write([byte]($(if ($size -ge 256) { 0 } else { $size })))
    $writer.Write([byte]0)
    $writer.Write([byte]0)
    $writer.Write([uint16]1)
    $writer.Write([uint16]32)
    $writer.Write([uint32]$pngBytes[$i].Length)
    $writer.Write([uint32]$offset)
    $offset += $pngBytes[$i].Length
}
foreach ($bytes in $pngBytes) { $writer.Write($bytes) }
$writer.Dispose()
$stream.Dispose()

foreach ($bmp in $bitmaps) { $bmp.Dispose() }

Write-Host ("icon: {0} bytes, {1} sizes -> {2}" -f (Get-Item $icoPath).Length, $sizes.Count, $icoPath)
Get-ChildItem $iconDir | Select-Object Name, Length
