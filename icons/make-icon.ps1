# Draws the DevDeck icon (a three-unit rack with status LEDs) at each size and packs
# icon.ico (PNG entries) + icon.png. Re-run after changing the drawing: pwsh -File make-icon.ps1
Add-Type -AssemblyName System.Drawing
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot

function New-RoundRect([single]$x, [single]$y, [single]$w, [single]$h, [single]$r) {
    $p = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $d = [Math]::Max(0.5, $r * 2)
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    $p
}

function Draw-Icon([int]$s) {
    $bmp = [System.Drawing.Bitmap]::new($s, $s, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.Clear([System.Drawing.Color]::Transparent)
    $u = $s / 16.0
    # rack body
    $body = New-RoundRect (0.5 * $u) (0.5 * $u) (15 * $u) (15 * $u) (3.2 * $u)
    $g.FillPath([System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml('#17191c')), $body)
    # three faceplates
    $face = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml('#3a3f46'))
    $leds = '#4cd681', '#4cd681', '#f4b13e'
    for ($i = 0; $i -lt 3; $i++) {
        $y = (2.2 + $i * 4.1) * $u
        $plate = New-RoundRect (2.2 * $u) $y (11.6 * $u) (3.3 * $u) ([Math]::Max(0.6, 0.9 * $u))
        $g.FillPath($face, $plate)
        $ledBrush = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml($leds[$i]))
        $r = 1.0 * $u
        $g.FillEllipse($ledBrush, (3.6 * $u), ($y + 1.65 * $u - $r), 2 * $r, 2 * $r)
        if ($s -ge 32) {
            # a readout slit on bigger sizes
            $slit = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml('#0b1413'))
            $g.FillRectangle($slit, (6.6 * $u), ($y + 1.15 * $u), (5.6 * $u), (1.0 * $u))
        }
    }
    $g.Dispose()
    $ms = [System.IO.MemoryStream]::new()
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    , $ms.ToArray()
}

$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256
$pngs = foreach ($s in $sizes) { , (Draw-Icon $s) }
[System.IO.File]::WriteAllBytes((Join-Path $here 'icon.png'), $pngs[-1])

$ms = [System.IO.MemoryStream]::new()
$w = [System.IO.BinaryWriter]::new($ms)
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $s = $sizes[$i]; $len = $pngs[$i].Length
    $dim = if ($s -ge 256) { 0 } else { $s }
    $w.Write([byte]$dim); $w.Write([byte]$dim); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([uint16]1); $w.Write([uint16]32); $w.Write([uint32]$len); $w.Write([uint32]$offset)
    $offset += $len
}
foreach ($p in $pngs) { $w.Write($p) }
$w.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $here 'icon.ico'), $ms.ToArray())
"wrote icon.ico ($($ms.Length) bytes) and icon.png"
