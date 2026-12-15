[CmdletBinding()]
param(
    [string]$Source,
    [string]$Destination
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

if (-not $Source) {
    $Source = Join-Path $PSScriptRoot '..\packaging\Clipmini.png'
}
if (-not $Destination) {
    $Destination = Join-Path $PSScriptRoot 'assets\Clipmini.ico'
}

$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256

function Get-OpaqueBounds([System.Drawing.Bitmap]$bitmap) {
    $rect = New-Object System.Drawing.Rectangle(0, 0, $bitmap.Width, $bitmap.Height)
    $data = $bitmap.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    try {
        $stride = $data.Stride
        $pixels = New-Object byte[] ($stride * $bitmap.Height)
        [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $pixels, 0, $pixels.Length)
    } finally {
        $bitmap.UnlockBits($data)
    }
    $minX = $bitmap.Width
    $minY = $bitmap.Height
    $maxX = -1
    $maxY = -1
    for ($y = 0; $y -lt $bitmap.Height; $y++) {
        $row = $y * $stride
        for ($x = 0; $x -lt $bitmap.Width; $x++) {
            if ($pixels[$row + $x * 4 + 3] -gt 0) {
                if ($x -lt $minX) { $minX = $x }
                if ($x -gt $maxX) { $maxX = $x }
                if ($y -lt $minY) { $minY = $y }
                if ($y -gt $maxY) { $maxY = $y }
            }
        }
    }
    if ($maxX -lt 0) { throw 'Source icon is fully transparent' }
    return New-Object System.Drawing.Rectangle($minX, $minY, ($maxX - $minX + 1), ($maxY - $minY + 1))
}

function New-ScaledBitmap([System.Drawing.Bitmap]$bitmap, [int]$width, [int]$height) {
    $scaled = New-Object System.Drawing.Bitmap($width, $height, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $graphics = [System.Drawing.Graphics]::FromImage($scaled)
    try {
        $graphics.CompositingMode = [System.Drawing.Drawing2D.CompositingMode]::SourceCopy
        $graphics.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $graphics.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
        $graphics.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
        $graphics.DrawImage($bitmap, (New-Object System.Drawing.Rectangle(0, 0, $width, $height)))
    } finally {
        $graphics.Dispose()
    }
    return $scaled
}

function Get-BgraBytes([System.Drawing.Bitmap]$bitmap) {
    $rect = New-Object System.Drawing.Rectangle(0, 0, $bitmap.Width, $bitmap.Height)
    $data = $bitmap.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    try {
        $stride = $data.Stride
        $pixels = New-Object byte[] ($stride * $bitmap.Height)
        [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $pixels, 0, $pixels.Length)
        return @{ Stride = $stride; Pixels = $pixels }
    } finally {
        $bitmap.UnlockBits($data)
    }
}

function Get-IconFrameBytes([System.Drawing.Bitmap]$bitmap) {
    $size = $bitmap.Width
    if ($size -ge 256) {
        $stream = New-Object System.IO.MemoryStream
        try {
            $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
            return $stream.ToArray()
        } finally {
            $stream.Dispose()
        }
    }

    $pixelData = Get-BgraBytes $bitmap
    $stride = $pixelData.Stride
    $pixels = $pixelData.Pixels
    $maskStride = [int]([Math]::Ceiling($size / 32.0) * 4)

    $stream = New-Object System.IO.MemoryStream
    $writer = New-Object System.IO.BinaryWriter($stream)
    try {
        $writer.Write([uint32]40)
        $writer.Write([int32]$size)
        $writer.Write([int32]($size * 2))
        $writer.Write([uint16]1)
        $writer.Write([uint16]32)
        $writer.Write([uint32]0)
        $writer.Write([uint32]($size * $size * 4 + $maskStride * $size))
        $writer.Write([int32]0)
        $writer.Write([int32]0)
        $writer.Write([uint32]0)
        $writer.Write([uint32]0)
        for ($y = $size - 1; $y -ge 0; $y--) {
            $writer.Write($pixels, $y * $stride, $size * 4)
        }
        $mask = New-Object byte[] $maskStride
        for ($y = $size - 1; $y -ge 0; $y--) {
            [Array]::Clear($mask, 0, $mask.Length)
            for ($x = 0; $x -lt $size; $x++) {
                if ($pixels[$y * $stride + $x * 4 + 3] -eq 0) {
                    $mask[$x -shr 3] = $mask[$x -shr 3] -bor (0x80 -shr ($x -band 7))
                }
            }
            $writer.Write($mask, 0, $mask.Length)
        }
        $writer.Flush()
        return $stream.ToArray()
    } finally {
        $writer.Dispose()
        $stream.Dispose()
    }
}

$sourcePath = (Resolve-Path -LiteralPath $Source).Path
$destinationPath = [System.IO.Path]::GetFullPath($Destination)
$sourceBitmap = New-Object System.Drawing.Bitmap($sourcePath)
try {
    $bounds = Get-OpaqueBounds $sourceBitmap
    $crop = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    try {
        $graphics = [System.Drawing.Graphics]::FromImage($crop)
        try {
            $graphics.CompositingMode = [System.Drawing.Drawing2D.CompositingMode]::SourceCopy
            $graphics.DrawImage($sourceBitmap, (New-Object System.Drawing.Rectangle(0, 0, $bounds.Width, $bounds.Height)), $bounds, [System.Drawing.GraphicsUnit]::Pixel)
        } finally {
            $graphics.Dispose()
        }

        $frames = New-Object System.Collections.Generic.List[object]
        foreach ($size in $sizes) {
            $current = $crop
            $owned = $false
            try {
                while ([Math]::Min($current.Width, $current.Height) -ge $size * 2) {
                    $next = New-ScaledBitmap $current ([int]($current.Width / 2)) ([int]($current.Height / 2))
                    if ($owned) { $current.Dispose() }
                    $current = $next
                    $owned = $true
                }
                $final = New-ScaledBitmap $current $size $size
                try {
                    $frames.Add([pscustomobject]@{
                        Size = $size
                        Bytes = (Get-IconFrameBytes $final)
                    })
                } finally {
                    $final.Dispose()
                }
            } finally {
                if ($owned) { $current.Dispose() }
            }
        }
    } finally {
        $crop.Dispose()
    }
} finally {
    $sourceBitmap.Dispose()
}

$directory = Split-Path -Parent $destinationPath
if (-not (Test-Path -LiteralPath $directory)) {
    New-Item -ItemType Directory -Path $directory -Force | Out-Null
}

$offset = 6 + 16 * $frames.Count
$stream = New-Object System.IO.MemoryStream
$writer = New-Object System.IO.BinaryWriter($stream)
try {
    $writer.Write([uint16]0)
    $writer.Write([uint16]1)
    $writer.Write([uint16]$frames.Count)
    foreach ($frame in $frames) {
        $dimension = if ($frame.Size -ge 256) { 0 } else { $frame.Size }
        $writer.Write([byte]$dimension)
        $writer.Write([byte]$dimension)
        $writer.Write([byte]0)
        $writer.Write([byte]0)
        $writer.Write([uint16]1)
        $writer.Write([uint16]32)
        $writer.Write([uint32]$frame.Bytes.Length)
        $writer.Write([uint32]$offset)
        $offset += $frame.Bytes.Length
    }
    foreach ($frame in $frames) {
        $writer.Write([byte[]]$frame.Bytes)
    }
    $writer.Flush()
    [System.IO.File]::WriteAllBytes($destinationPath, $stream.ToArray())
} finally {
    $writer.Dispose()
    $stream.Dispose()
}

Write-Output "Wrote $destinationPath ($($frames.Count) sizes)"
