# Capture Windows interface screenshots from an isolated synthetic library, for CI review.
param(
    [Parameter(Mandatory)][string] $Executable,
    [Parameter(Mandatory)][string] $PicturesDir
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'windows_ui_driver.ps1')
[void][AlbumenUiWin32]::SetProcessDpiAwarenessContext([IntPtr] -4)
Add-Type -AssemblyName System.Drawing

$exe = (Resolve-Path -LiteralPath $Executable).Path
$picDir = [System.IO.Path]::GetFullPath($PicturesDir)
New-Item -ItemType Directory -Path $picDir -Force | Out-Null
$swTotal = [System.Diagnostics.Stopwatch]::StartNew()
$work = Join-Path ([System.IO.Path]::GetTempPath()) ('albumen-pictures-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work -Force | Out-Null
$oldLocalAppData = $env:LOCALAPPDATA
$env:LOCALAPPDATA = Join-Path $work 'localappdata'

function Wait-PreviewOpenPixels {
    param($Handle, $Layout, $Base, [int] $TimeoutMs = 1500)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $ci = Get-WindowClientInfo $Handle
        $s = Read-QuickSample $ci $Layout
        # The numbers on these photos are white, so only what is around the look counts.
        if ((Test-ScrimDimmed $Base.ScrimL $s.ScrimL) -and (Test-ScrimDimmed $Base.ScrimR $s.ScrimR)) {
            Start-Sleep -Milliseconds 300
            return $true
        }
        Start-Sleep -Milliseconds 30
    }
    return $false
}

function Wait-PreviewClosedPixels {
    param($Handle, $Layout, $Base, [int] $TimeoutMs = 2000)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $ci = Get-WindowClientInfo $Handle
        $s = Read-QuickSample $ci $Layout
        if (Test-PhotoSampleClosed $s $Base) { return $true }
        Start-Sleep -Milliseconds 30
    }
    return $false
}

# The sidebar while it moves, where black blocks have been reported. Raw pixels are kept in memory
# first, so writing the files never spaces the pictures apart.
function Save-SidebarFrames {
    param([IntPtr] $Handle, $ClientInfo, [string] $Name, [string] $OutDir)
    $count = 24
    $size = New-Object System.Drawing.Size($ClientInfo.PixelW, $ClientInfo.PixelH)
    $frames = for ($i = 0; $i -lt $count; $i++) {
        $bitmap = New-Object System.Drawing.Bitmap($ClientInfo.PixelW, $ClientInfo.PixelH, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
        [pscustomobject]@{ Bitmap = $bitmap; Graphics = [System.Drawing.Graphics]::FromImage($bitmap); At = 0.0 }
    }
    try {
        Move-ClientPointer $ClientInfo 24.0 24.0
        Start-Sleep -Milliseconds 300
        # The first picture takes longer than all others.
        $frames[0].Graphics.CopyFromScreen($ClientInfo.ScreenX, $ClientInfo.ScreenY, 0, 0, $size)
        $clock = [System.Diagnostics.Stopwatch]::StartNew()
        [void][AlbumenUiWin32]::SendMouse(0x0002, 0)
        [void][AlbumenUiWin32]::SendMouse(0x0004, 0)
        foreach ($frame in $frames) {
            $frame.At = $clock.Elapsed.TotalMilliseconds
            $frame.Graphics.CopyFromScreen($ClientInfo.ScreenX, $ClientInfo.ScreenY, 0, 0, $size)
            # Together they cover the whole movement on a fast and on a slow machine.
            while ($clock.Elapsed.TotalMilliseconds -lt $frame.At + 16) { [System.Threading.Thread]::Sleep(1) }
        }
        # The edge of the pane is where the background changes, below the last entry.
        $edges = foreach ($frame in $frames) {
            $y = [int](500 * $ClientInfo.Scale)
            $first = $frame.Bitmap.GetPixel(4, $y)
            $x = 4
            while ($x -lt [int](260 * $ClientInfo.Scale) -and $frame.Bitmap.GetPixel($x, $y) -eq $first) { $x++ }
            $x
        }
        $moving = @($edges | Sort-Object -Unique).Count
        $times = for ($i = 0; $i -lt $count; $i++) { '{0:N0}ms:{1}' -f $frames[$i].At, @($edges)[$i] }
        Write-Host "Edge of the sidebar, ${Name}: $($times -join ' ')"
        $last = -1
        for ($i = 0; $i -lt $count; $i++) {
            if (@($edges)[$i] -eq $last) { continue }
            $last = @($edges)[$i]
            $frames[$i].Bitmap.Save((Join-Path $OutDir ('sidebar-{0}-{1:D2}.png' -f $Name, $i)), [System.Drawing.Imaging.ImageFormat]::Png)
        }
        if ($moving -lt 4) { Write-Output "::warning::Only $moving positions of the sidebar were seen ($Name)" }
    } finally {
        foreach ($frame in $frames) { $frame.Graphics.Dispose(); $frame.Bitmap.Dispose() }
    }
}

try {
    $genDir = Join-Path $work 'gen'
    & python (Join-Path $PSScriptRoot 'make_fixtures.py') --out $genDir --count 48
    if ($LASTEXITCODE -ne 0) { throw "make_fixtures.py exited with $LASTEXITCODE" }

    $photoRoot = Join-Path $work 'library-photos'
    $dirA = Join-Path $photoRoot 'Alpha'
    $dirB = Join-Path $photoRoot 'Beta'
    $dirDup = Join-Path $photoRoot 'Gamma-copies'
    New-Item -ItemType Directory -Path $dirA, $dirB, $dirDup -Force | Out-Null
    for ($i = 1; $i -le 48; $i++) {
        $src = Join-Path $genDir ('Albumen-{0:D2}.jpg' -f $i)
        $dest = if ($i -le 24) { $dirA } else { $dirB }
        Copy-Item -LiteralPath $src -Destination $dest
    }
    for ($i = 1; $i -le 8; $i++) {
        $src = Join-Path $dirA ('Albumen-{0:D2}.jpg' -f $i)
        Copy-Item -LiteralPath $src -Destination (Join-Path $dirDup ('exact-copy-{0:D2}.jpg' -f $i))
    }

    foreach ($theme in @('light', 'dark')) {
        $inst = Start-IsolatedAppInstance -SourceExe $exe -ParentDir $work -PhotoRoot $photoRoot -Theme $theme
        $hwnd = $inst.Handle
        try {
            if (-not (Wait-AlbumenGridReady -Handle $hwnd -TimeoutSec 25.0)) {
                Save-WindowImage $hwnd (Join-Path $picDir "$theme-library-not-ready.png")
                throw "Grid did not show vivid thumbnails for theme $theme"
            }
            Start-Sleep -Milliseconds 500
            Set-WindowInFront $hwnd
            $ci = Get-WindowClientInfo $hwnd
            $layout = Get-GridLayout $ci.LogicalW $ci.LogicalH $true $ci.Scale

            # 1. Library grid
            Save-WindowImage $hwnd (Join-Path $picDir "$theme-library.png")
            $baseLibrary = Read-QuickSample $ci $layout

            # 2. Quick Look held with real Space
            Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
            Start-Sleep -Milliseconds 80
            $basePeek = Read-QuickSample $ci $layout
            [void][AlbumenUiWin32]::SendKey(0x20, $false)
            try {
                if (-not (Wait-PreviewOpenPixels $hwnd $layout $basePeek 1500)) {
                    Save-WindowImage $hwnd (Join-Path $picDir "$theme-quick-view-failed.png")
                    throw "Quick Look did not open within 1500ms for theme $theme"
                }
                Save-WindowImage $hwnd (Join-Path $picDir "$theme-quick-view.png")
            } finally {
                [void][AlbumenUiWin32]::SendKey(0x20, $true)
            }
            if (-not (Wait-PreviewClosedPixels $hwnd $layout $basePeek 2000)) {
                Save-WindowImage $hwnd (Join-Path $picDir "$theme-quick-view-stuck.png")
                throw "Quick Look did not close after Space release for theme $theme"
            }

            # 3. Full viewer (single click on first tile), then Escape back
            Invoke-ClientClick $ci $layout.Tile0X $layout.Tile0Y
            Start-Sleep -Milliseconds 1800
            Set-WindowInFront $hwnd
            Save-WindowImage $hwnd (Join-Path $picDir "$theme-viewer.png")
            [void][AlbumenUiWin32]::SendKey(0x1B, $false)
            [void][AlbumenUiWin32]::SendKey(0x1B, $true)
            if (-not (Wait-PreviewClosedPixels $hwnd $layout $baseLibrary 2000)) {
                [void][AlbumenUiWin32]::SendKey(0x1B, $false)
                [void][AlbumenUiWin32]::SendKey(0x1B, $true)
                if (-not (Wait-PreviewClosedPixels $hwnd $layout $baseLibrary 2000)) {
                    Save-WindowImage $hwnd (Join-Path $picDir "$theme-viewer-stuck.png")
                    throw "Viewer did not close on Escape for theme $theme"
                }
            }

            # 4. Settings (sidebar footer bottom entry)
            $ci = Get-WindowClientInfo $hwnd
            $layout = Get-GridLayout $ci.LogicalW $ci.LogicalH $true $ci.Scale
            Invoke-ClientClick $ci 100.0 ($ci.LogicalH - 24.0)
            Start-Sleep -Milliseconds 1000
            Save-WindowImage $hwnd (Join-Path $picDir "$theme-settings.png")

            # 5. Duplicates (auto exact scan on open)
            Invoke-ClientClick $ci 100.0 ($ci.LogicalH - 63.0)
            Start-Sleep -Milliseconds 4000
            Save-WindowImage $hwnd (Join-Path $picDir "$theme-duplicates.png")

            # Back to Timeline and ready for the sidebar animation
            Invoke-ClientClick $ci 100.0 70.0
            if (-not (Wait-AlbumenGridReady -Handle $hwnd -TimeoutSec 12.0)) {
                Save-WindowImage $hwnd (Join-Path $picDir "$theme-return-grid-failed.png")
                throw "Did not return to populated Timeline for sidebar close capture ($theme)"
            }
            Start-Sleep -Milliseconds 700
            Set-WindowInFront $hwnd
            Start-Sleep -Milliseconds 150
            $ci = Get-WindowClientInfo $hwnd
            Save-SidebarFrames -Handle $hwnd -ClientInfo $ci -Name "$theme-close" -OutDir $picDir
            Start-Sleep -Milliseconds 600
            Save-SidebarFrames -Handle $hwnd -ClientInfo $ci -Name "$theme-open" -OutDir $picDir
        } catch {
            $tag = ('{0}-failure-{1}' -f $theme, ([DateTime]::UtcNow.ToString('HHmmss')))
            try { Save-WindowImage $hwnd (Join-Path $picDir "$tag.png") } catch { Write-Warning $_ }
            throw
        } finally {
            Close-IsolatedAppInstance $inst
        }
    }
} finally {
    $env:LOCALAPPDATA = $oldLocalAppData
    try { Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction Stop } catch { Write-Warning $_ }
}

$seconds = [int]$swTotal.Elapsed.TotalSeconds
$line = "Windows interface picture capture completed in ${seconds}s ($($PicturesDir))"
Write-Output $line
if ($env:GITHUB_STEP_SUMMARY) { $line | Out-File -FilePath $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8 }
if ($seconds -gt 180) { Write-Output "::warning::Windows picture capture exceeded 180s target (${seconds}s)" }
