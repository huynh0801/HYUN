# Rebuild the Windows icon, notification image and in-app mark from the same master.
param([switch]$PrivateLogo)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$dir = $PSScriptRoot
$name = if ($PrivateLogo) { 'hyun-private' } else { 'hyun' }
$ico = if ($PrivateLogo) { 'hyun-private.ico' } else { 'madify.ico' }
$source = [Drawing.Bitmap]::FromFile("$dir\$name.png")
function Get-MarkPng([int]$size) {
  # Use the centered 512px logo region from the original 1024px artwork.
  $tile = [Drawing.Bitmap]::new($size, $size)
  $g = [Drawing.Graphics]::FromImage($tile)
  $stream = [IO.MemoryStream]::new()
  try {
    $g.InterpolationMode = 'HighQualityBicubic'
    $g.PixelOffsetMode = 'HighQuality'
    $g.CompositingMode = 'SourceCopy'
    $target = [Drawing.Rectangle]::new(0, 0, $size, $size)
    $g.DrawImage($source, $target, 256, 256, 512, 512, [Drawing.GraphicsUnit]::Pixel)
    $tile.Save($stream, [Drawing.Imaging.ImageFormat]::Png)
    return ,$stream.ToArray()
  } finally {
    $stream.Dispose()
    $g.Dispose()
    $tile.Dispose()
  }
}
$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256
try {
  if (!$PrivateLogo) { [IO.File]::WriteAllBytes("$dir\icon.png", (Get-MarkPng 512)) }
  $png = foreach ($s in $sizes) { Get-MarkPng $s }
  [IO.File]::WriteAllBytes("$dir\$name-mark.png", $png[$sizes.IndexOf(128)])
} finally {
  $source.Dispose()
}
$out = New-Object IO.MemoryStream; $w = New-Object IO.BinaryWriter $out
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count); $at = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
  $q = [byte]($sizes[$i] % 256); $w.Write($q); $w.Write($q); $w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]32)
  $w.Write([uint32]$png[$i].Length); $w.Write([uint32]$at); $at += $png[$i].Length
}
$png | ForEach-Object { $w.Write([byte[]]$_) }
[IO.File]::WriteAllBytes("$dir\$ico", $out.ToArray())
$w.Dispose()
$out.Dispose()
