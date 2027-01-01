# Windows GUI processes can outlive a direct invocation in PowerShell.
param(
    [Parameter(Mandatory)][string] $Executable,
    [switch] $Benchmark
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'windows_ui_driver.ps1')
[void][AlbumenUiWin32]::SetProcessDpiAwarenessContext([IntPtr] -4)
$exe = (Resolve-Path -LiteralPath $Executable).Path

function Invoke-AlbumenCheck {
    param([string[]] $Options, [string] $ExpectedOutput, [int] $ExpectedExit = 0)

    $stdout = [System.IO.Path]::GetTempFileName()
    $stderr = [System.IO.Path]::GetTempFileName()
    try {
        $process = Start-Process -FilePath $exe -ArgumentList $Options -Wait -PassThru `
            -RedirectStandardOutput $stdout -RedirectStandardError $stderr
        # The harness reports its results on stderr, including on success.
        $output = (Get-Content -LiteralPath $stdout, $stderr -Encoding utf8) -join "`n"
        if ($process.ExitCode -ne $ExpectedExit -or $output -notmatch $ExpectedOutput) {
            throw "Albumen $Options exited with $($process.ExitCode), expected $ExpectedExit and '$ExpectedOutput'.`n$output"
        }
        Write-Output $output
    } finally {
        Remove-Item -LiteralPath $stdout, $stderr -Force
    }
}

Invoke-AlbumenCheck -Options '--help' -ExpectedOutput 'Usage: albumen'
Invoke-AlbumenCheck -Options '--invalid-option' -ExpectedOutput 'albumen:' -ExpectedExit 1
Invoke-AlbumenCheck -Options '--smoke-test' -ExpectedOutput 'smoke test: ok'
Invoke-AlbumenCheck -Options '--smoke-test', '--renderer', 'software' -ExpectedOutput 'smoke test: ok .*renderer=software'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class AlbumenWindowTest {
    [DllImport("user32.dll")]
    public static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);
}
'@

function Get-ChildProcessIds {
    param([int] $ParentId)
    foreach ($child in @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $ParentId" -ErrorAction SilentlyContinue)) {
        $child.ProcessId
        Get-ChildProcessIds -ParentId $child.ProcessId
    }
}

function Test-AlbumenWindowClose {
    param([string] $ScanRoot)

    $root = Join-Path ([System.IO.Path]::GetTempPath()) ("albumen-close-" + [guid]::NewGuid().ToString('N'))
    $runDir = Join-Path $root 'portable'
    $dataDir = Join-Path $runDir 'data'
    New-Item -ItemType Directory -Path $dataDir -Force | Out-Null
    Copy-Item -LiteralPath $exe -Destination (Join-Path $runDir 'albumen.exe')
    Set-Content -LiteralPath (Join-Path $runDir 'portable.txt') -Value 'portable' -Encoding ascii

    $rootsToml = ''
    if ($ScanRoot) {
        $tomlPath = $ScanRoot.Replace('\', '\\').Replace('"', '\"')
        $rootsToml = 'library_roots = ["' + $tomlPath + '"]'
    }
    $config = @(
        'schema_version = 1'
        $rootsToml
        'all_local_disks_authorized = false'
        'auto_scan = "live"'
        'check_updates_on_startup = false'
    ) -join "`n"
    [System.IO.File]::WriteAllText((Join-Path $dataDir 'config.toml'), $config, [System.Text.UTF8Encoding]::new($false))

    $oldLocalAppData = $env:LOCALAPPDATA
    $env:LOCALAPPDATA = Join-Path $root 'localappdata'
    $process = $null
    $childIds = @()
    try {
        $runExe = Join-Path $runDir 'albumen.exe'
        $process = Start-Process -FilePath $runExe -WorkingDirectory $runDir -PassThru `
            -RedirectStandardOutput (Join-Path $root 'stdout.log') `
            -RedirectStandardError (Join-Path $root 'stderr.log')

        # By then, a scan has been running for a while.
        $handle = Wait-AppWindow -Process $process
        $childIds = @(Get-ChildProcessIds -ParentId $process.Id)
        $posted = [AlbumenWindowTest]::PostMessage($handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
        $exited = $process.WaitForExit(5000)
        if (-not $exited) {
            Write-Output ("Asked window 0x{0:x} of:`n{1}" -f $handle.ToInt64(), [AlbumenUiWin32]::WindowsOf([uint32]$process.Id))
            try {
                $threads = $process.Threads | ForEach-Object { "  tid=$($_.Id) state=$($_.ThreadState) wait=$($_.WaitReason)" }
                Write-Output "Remaining threads for pid $($process.Id):`n$($threads -join "`n")"
            } catch { Write-Output "Could not read threads: $($_.Exception.Message)" }
            $left = Get-CimInstance Win32_Process | Where-Object {
                $_.ProcessId -eq $process.Id -or $_.ParentProcessId -eq $process.Id -or $_.ExecutablePath -eq $runExe
            }
            Write-Output "Remaining processes:`n$($left | ForEach-Object { "  pid=$($_.ProcessId) ppid=$($_.ParentProcessId) name=$($_.Name)" })"
            # What every thread is doing. The program knows where its symbols are.
            $debugger = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Debuggers\x64\cdb.exe'
            if (Test-Path -LiteralPath $debugger) {
                & $debugger -pv -p $process.Id -lines -c '~*kc 40; qd' 2>&1 | Select-Object -First 1200 | Write-Output
            } else {
                Write-Output "No debugger at $debugger"
            }
            # The app writes down what it is waiting for.
            Write-Output "WM_CLOSE was accepted: $posted"
            Get-ChildItem -LiteralPath $runDir -Recurse -Filter '*.log' -ErrorAction SilentlyContinue | ForEach-Object {
                Write-Output "--- $($_.Name)"
                Get-Content -LiteralPath $_.FullName -Tail 40 -ErrorAction SilentlyContinue
            }
            & taskkill.exe /PID $process.Id /T /F | Out-Null
            throw "Albumen pid $($process.Id) did not exit within 5 seconds of WM_CLOSE"
        }

        Start-Sleep -Milliseconds 200
        $survivors = @($childIds | Where-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue })
        $survivors += @(Get-CimInstance Win32_Process -Filter "Name = 'albumen.exe'" -ErrorAction SilentlyContinue |
            Where-Object { $_.ExecutablePath -eq $runExe } | ForEach-Object { $_.ProcessId })
        $survivors = @($survivors | Sort-Object -Unique)
        if ($survivors.Count -gt 0) {
            $details = Get-CimInstance Win32_Process | Where-Object { $survivors -contains $_.ProcessId } |
                ForEach-Object { "  pid=$($_.ProcessId) name=$($_.Name)" }
            throw "Albumen left child processes running:`n$($details -join "`n")"
        }
    } catch {
        if ($process -and -not $process.HasExited) {
            & taskkill.exe /PID $process.Id /T /F 2>$null | Out-Null
        }
        foreach ($id in $childIds) {
            Stop-Process -Id $id -Force -ErrorAction SilentlyContinue
        }
        throw
    } finally {
        $env:LOCALAPPDATA = $oldLocalAppData
        if ($process) { $process.Dispose() }
        try { Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction Stop } catch { Write-Warning $_ }
    }
}

# Every check runs, whatever happens to the ones before it, so one run tells everything.
$failures = [System.Collections.Generic.List[string]]::new()
function Invoke-Check {
    param([string] $Name, [scriptblock] $Check)
    try { & $Check } catch {
        Write-Output "FAILED $Name`: $_"
        $failures.Add("$Name`: $_")
    }
}

Invoke-Check 'closing the window' {
    $scanPhotos = Join-Path ([System.IO.Path]::GetTempPath()) ("albumen-close-photos-" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $scanPhotos -Force | Out-Null
    try {
        Add-Type -AssemblyName System.Drawing
        $bitmap = [System.Drawing.Bitmap]::new(640, 480)
        $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
        $brush = [System.Drawing.SolidBrush]::new([System.Drawing.Color]::SteelBlue)
        try {
            for ($i = 0; $i -lt 3000; $i++) {
                $brush.Color = [System.Drawing.Color]::FromArgb(($i * 37) % 256, ($i * 73) % 256, ($i * 19) % 256)
                $graphics.FillRectangle($brush, 0, 0, 640, 480)
                $path = Join-Path $scanPhotos ('photo-{0:D4}.jpg' -f $i)
                $bitmap.Save($path, [System.Drawing.Imaging.ImageFormat]::Jpeg)
            }
        } finally {
            $brush.Dispose()
            $graphics.Dispose()
            $bitmap.Dispose()
        }

        for ($i = 0; $i -lt 20; $i++) {
            $scanRoot = if (($i % 2) -eq 1) { $scanPhotos } else { '' }
            Test-AlbumenWindowClose -ScanRoot $scanRoot
            Write-Output ("window close {0}/20 ok (scan={1})" -f ($i + 1), [bool]$scanRoot)
        }
    } finally {
        Remove-Item -LiteralPath $scanPhotos -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Wait-QuickLookOpen {
    param($Handle, $Layout, $BaseSample, $ExpectedColor, [string]$FailureDir, [string]$BaselineShot, [string]$Context, [int]$TimeoutMs = 1000)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $last = $null
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $ci = Get-WindowClientInfo $Handle
        $last = Read-QuickSample $ci $Layout
        if (Test-PhotoSampleOpen $last $BaseSample $ExpectedColor) {
            return [int]$sw.ElapsedMilliseconds
        }
        Start-Sleep -Milliseconds 25
    }
    New-Item -ItemType Directory -Path $FailureDir -Force | Out-Null
    $shot = Join-Path $FailureDir ($Context + '-open-failed.png')
    Save-WindowImage $Handle $shot
    Copy-Item -LiteralPath $BaselineShot -Destination (Join-Path $FailureDir ($Context + '-baseline.png')) -Force
    $msg = "$Context failed OPEN within ${TimeoutMs}ms. " +
        "center=$(Format-MeanRgb $last.Center) baseCenter=$(Format-MeanRgb $BaseSample.Center) " +
        "scrimL=$(Format-MeanRgb $last.ScrimL) (base $(Format-MeanRgb $BaseSample.ScrimL)) " +
        "scrimR=$(Format-MeanRgb $last.ScrimR) (base $(Format-MeanRgb $BaseSample.ScrimR)). Screenshot: $shot"
    throw $msg
}

function Wait-QuickLookClosed {
    param($Handle, $Layout, $BaseSample, [string]$FailureDir, [string]$BaselineShot, [string]$Context, [int]$TimeoutMs = 1000)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $last = $null
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $ci = Get-WindowClientInfo $Handle
        $last = Read-QuickSample $ci $Layout
        if (Test-PhotoSampleClosed $last $BaseSample) {
            return [int]$sw.ElapsedMilliseconds
        }
        Start-Sleep -Milliseconds 25
    }
    New-Item -ItemType Directory -Path $FailureDir -Force | Out-Null
    $shot = Join-Path $FailureDir ($Context + '-close-failed.png')
    Save-WindowImage $Handle $shot
    Copy-Item -LiteralPath $BaselineShot -Destination (Join-Path $FailureDir ($Context + '-baseline.png')) -Force
    $msg = "$Context failed CLOSE/RESTORE within ${TimeoutMs}ms. " +
        "center=$(Format-MeanRgb $last.Center) baseCenter=$(Format-MeanRgb $BaseSample.Center) " +
        "scrimL=$(Format-MeanRgb $last.ScrimL) (base $(Format-MeanRgb $BaseSample.ScrimL)) " +
        "scrimR=$(Format-MeanRgb $last.ScrimR) (base $(Format-MeanRgb $BaseSample.ScrimR)). Screenshot: $shot"
    throw $msg
}

function Test-AlbumenSpaceQuickLook {
    param([string] $SourceExe)
    Add-Type -AssemblyName System.Drawing

    $tempBase = [System.IO.Path]::GetTempPath()
    $failureDir = if ($env:RUNNER_TEMP) { Join-Path $env:RUNNER_TEMP 'albumen-space-failures' } else { Join-Path $tempBase 'albumen-space-failures' }
    $work = Join-Path $tempBase ('albumen-space-work-' + [guid]::NewGuid().ToString('N'))
    $photosRoot = Join-Path $work 'photos'
    New-Item -ItemType Directory -Path $photosRoot -Force | Out-Null

    $palette = New-Object 'double[,]' 48, 3
    $baseUtc = [DateTime]::UtcNow.AddMinutes(-10)
    $bmp = New-Object System.Drawing.Bitmap(960, 640)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    try {
        for ($i = 0; $i -lt 48; $i++) {
            $c = Get-VividColor $i
            $palette[$i, 0] = $c[0]; $palette[$i, 1] = $c[1]; $palette[$i, 2] = $c[2]
            $sub = Join-Path $photosRoot ('album-' + ($i % 4))
            New-Item -ItemType Directory -Path $sub -Force | Out-Null
            $path = Join-Path $sub ('photo-{0:D3}.jpg' -f $i)
            $g.Clear([System.Drawing.Color]::FromArgb($c[0], $c[1], $c[2]))
            $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Jpeg)
            $stamp = $baseUtc.AddSeconds(-$i)
            $item = Get-Item -LiteralPath $path
            $item.LastWriteTimeUtc = $stamp
            $item.CreationTimeUtc = $stamp
        }
    } finally {
        $g.Dispose()
        $bmp.Dispose()
    }

    $oldLocalAppData = $env:LOCALAPPDATA
    $env:LOCALAPPDATA = Join-Path $work 'localappdata'
    $sequences = @(
        'hover-then-space',
        'hold-space-then-move',
        'switch-photo-while-holding',
        'album-click-then-space',
        'scroll-then-space-no-move',
        'switch-window-back-space'
    )
    $allLatencies = @{}
    try {
        foreach ($seq in $sequences) {
            $seqDir = Join-Path $work $seq
            New-Item -ItemType Directory -Path $seqDir -Force | Out-Null
            $inst = Start-IsolatedAppInstance -SourceExe $SourceExe -ParentDir $seqDir -PhotoRoot $photosRoot -Theme 'light'
            $otherProc = $null
            $otherHwnd = [IntPtr]::Zero
            try {
                $hwnd = $inst.Handle
                $fgOk = $false
                for ($try = 0; $try -lt 20 -and -not $fgOk; $try++) {
                    $fgOk = [AlbumenUiWin32]::ForceForeground($hwnd)
                    if (-not $fgOk) { Start-Sleep -Milliseconds 100 }
                }
                if (-not $fgOk) { throw "Could not bring Albumen to foreground for $seq" }
                if (-not (Wait-AlbumenGridReady -Handle $hwnd -TimeoutSec 25.0)) {
                    $shot = Join-Path $failureDir ('grid-not-ready-' + $seq + '.png')
                    Save-WindowImage $hwnd $shot
                    throw "Grid thumbnails did not become vivid for $seq; screenshot: $shot"
                }
                Start-Sleep -Milliseconds 300
                $ci = Get-WindowClientInfo $hwnd
                $layout = Get-GridLayout $ci.LogicalW $ci.LogicalH $true $ci.Scale
                $baselineShot = Join-Path $seqDir 'baseline.png'
                Save-WindowImage $hwnd $baselineShot

                $expected0 = [double[]]@($palette[0, 0], $palette[0, 1], $palette[0, 2])
                $expected1 = [double[]]@($palette[1, 0], $palette[1, 1], $palette[1, 2])
                $openMs = 0
                $switchMs = 0
                $closeMs = 0

                # What each album looks like at rest. Space follows right after the click, while the
                # page is still changing, so a sample from that moment shows neither page.
                $albumBase = @{}
                if ($seq -eq 'album-click-then-space') {
                    foreach ($albumY in $layout.FirstAlbumY, $layout.SecondAlbumY) {
                        Invoke-ClientClick $ci 100.0 $albumY
                        Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
                        Start-Sleep -Milliseconds 1500
                        $albumBase[$albumY] = Read-QuickSample $ci $layout
                    }
                    # The clicks alone, to tell a lost click from a look that did not end.
                    $lost = 0
                    for ($click = 0; $click -lt 30; $click++) {
                        $albumY = if (($click % 2) -eq 0) { $layout.FirstAlbumY } else { $layout.SecondAlbumY }
                        Invoke-ClientClick $ci 100.0 $albumY
                        Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
                        $shown = $false
                        for ($wait = 0; $wait -lt 20 -and -not $shown; $wait++) {
                            Start-Sleep -Milliseconds 100
                            $shown = Test-ColorClose (Read-QuickSample $ci $layout).Center $albumBase[$albumY].Center 24.0
                        }
                        if (-not $shown) {
                            $lost++
                            Write-Host "Click $click had no effect: $([AlbumenUiWin32]::InputState($hwnd))"
                        }
                    }
                    Write-Host "Clicks on albums without effect: $lost of 30"
                    if ($lost -gt 0) { throw "$lost of 30 clicks on albums had no effect" }
                }

                if ($seq -eq 'switch-window-back-space') {
                    # A separate WinForms window (not Albumen: single-instance pipe is per user).
                    $formScript = @'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$f = New-Object System.Windows.Forms.Form
$f.Text = 'AlbumenFocusTarget'
$f.Width = 180
$f.Height = 110
$f.Opacity = 0.85
$f.TopMost = $true
$f.KeyPreview = $true
$f.Add_KeyDown({
    param($senderObject, $keyEvent)
    if ($keyEvent.KeyCode -eq [System.Windows.Forms.Keys]::Space) { $senderObject.Text = 'AlbumenSpaceReceived' }
})
$f.StartPosition = 'Manual'
$f.Location = New-Object System.Drawing.Point(1350, 650)
$f.Show()
[System.Windows.Forms.Application]::Run($f)
'@
                    $encodedForm = [Convert]::ToBase64String([System.Text.Encoding]::Unicode.GetBytes($formScript))
                    # A console host can take the foreground and cover the test tile
                    # after the form opens. Start only the GUI and verify its identity.
                    $startInfo = [Diagnostics.ProcessStartInfo]::new('powershell.exe', "-NoProfile -NonInteractive -STA -EncodedCommand $encodedForm")
                    $startInfo.UseShellExecute = $false
                    $startInfo.CreateNoWindow = $true
                    $otherProc = [Diagnostics.Process]::Start($startInfo)
                    $otherDeadline = [DateTime]::UtcNow.AddSeconds(15)
                    while ([DateTime]::UtcNow -lt $otherDeadline -and $otherHwnd -eq [IntPtr]::Zero) {
                        $candidate = [AlbumenUiWin32]::VisibleWindowForPid([uint32]$otherProc.Id)
                        if ($candidate -ne [IntPtr]::Zero -and [AlbumenUiWin32]::WindowTitle($candidate) -eq 'AlbumenFocusTarget') {
                            $otherHwnd = $candidate
                        }
                        if ($otherHwnd -eq [IntPtr]::Zero) { Start-Sleep -Milliseconds 100 }
                    }
                    if ($otherHwnd -eq [IntPtr]::Zero) { throw 'Focus target window did not appear within 15s' }
                    # It takes the keyboard by itself once more when it has started.
                    Start-Sleep -Milliseconds 2000
                    # The foreground window receives the real key. Keep it small enough
                    # to cover just part of the tile, clear of all three sample patches.
                    $pt = ConvertTo-ScreenPoint $ci $layout.Tile0X $layout.Tile0Y
                    $park = { [void][AlbumenUiWin32]::MoveWindow($otherHwnd, ($ci.ScreenX + 5), ($ci.ScreenY + 4), 180, 110, $true) }
                    $cover = { [void][AlbumenUiWin32]::MoveWindow($otherHwnd, ($pt.X - 50), ($pt.Y - 40), 180, 110, $true) }
                    $down = {
                        if ([AlbumenUiWin32]::GetForegroundWindow() -ne $otherHwnd) { throw 'Space test lost the foreground form' }
                        if (-not [AlbumenUiWin32]::SendKey(0x20, $false)) { throw 'SendInput failed' }
                    }
                    $up = { [void][AlbumenUiWin32]::SendKey(0x20, $true) }
                    & $park
                    Set-WindowInFront $hwnd
                    Set-WindowInFront $otherHwnd
                    Move-ClientPointer $ci 12.0 140.0
                    Start-Sleep -Milliseconds 100
                    $base = Read-QuickSample $ci $layout
                    try {
                        & $down
                        Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
                        Start-Sleep -Milliseconds 480
                        if (-not (Test-PhotoSampleClosed (Read-QuickSample $ci $layout) $base)) { throw 'Space was already held on entry' }
                        & $up
                        Start-Sleep -Milliseconds 100
                        & $down
                        Start-Sleep -Milliseconds 45
                        & $up
                        Start-Sleep -Milliseconds 300
                        if (-not (Test-PhotoSampleClosed (Read-QuickSample $ci $layout) $base)) { throw 'Short tap opened inactive preview' }
                        & $down
                        [void](Wait-QuickLookOpen $hwnd $layout $base $expected0 $failureDir $baselineShot 'inactive-hold')
                        if ([AlbumenUiWin32]::GetForegroundWindow() -ne $otherHwnd) { throw 'Preview took focus' }
                        & $cover
                        [void](Wait-QuickLookClosed $hwnd $layout $base $failureDir $baselineShot 'partial-overlap')
                        if ([AlbumenUiWin32]::GetForegroundWindow() -ne $otherHwnd) { throw 'Covered preview stole focus' }
                        & $up
                        Start-Sleep -Milliseconds 100
                        & $down
                        Start-Sleep -Milliseconds 450
                        if (-not (Test-PhotoSampleClosed (Read-QuickSample $ci $layout) $base)) { throw 'Preview came through another window' }
                        & $up
                        if ([AlbumenUiWin32]::WindowTitle($otherHwnd) -ne 'AlbumenSpaceReceived') { throw 'Foreground form missed Space' }
                        Write-Host 'Inactive Quick Look verified: held entry, short tap, fresh hold, translucent topmost overlap, foreground Space.'
                    } finally {
                        & $up
                        & $park
                    }
                }

                for ($iter = 1; $iter -le 10; $iter++) {
                    $context = ('{0} iteration {1}/10' -f $seq, $iter)
                    $spaceDown = $false
                    try {
                        $ci = Get-WindowClientInfo $hwnd
                        $layout = Get-GridLayout $ci.LogicalW $ci.LogicalH $true $ci.Scale
                        switch ($seq) {
                            'hover-then-space' {
                                Set-WindowInFront $hwnd
                                Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
                                Start-Sleep -Milliseconds 80
                                $base = Read-QuickSample $ci $layout
                                if (-not [AlbumenUiWin32]::SendKey(0x20, $false)) { throw 'SendInput Space down failed' }
                                $spaceDown = $true
                                $openMs = [Math]::Max($openMs, (Wait-QuickLookOpen $hwnd $layout $base $expected0 $failureDir $baselineShot $context))
                                [void][AlbumenUiWin32]::SendKey(0x20, $true); $spaceDown = $false
                                $closeMs = [Math]::Max($closeMs, (Wait-QuickLookClosed $hwnd $layout $base $failureDir $baselineShot $context))
                            }
                            'hold-space-then-move' {
                                Set-WindowInFront $hwnd
                                # Sidebar Timeline row is inside navigation (Peek.held=true) with no photo target.
                                Move-ClientPointer $ci 100.0 70.0
                                Start-Sleep -Milliseconds 80
                                $base = Read-QuickSample $ci $layout
                                if (-not [AlbumenUiWin32]::SendKey(0x20, $false)) { throw 'SendInput Space down failed' }
                                $spaceDown = $true
                                Start-Sleep -Milliseconds 80
                                Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
                                $openMs = [Math]::Max($openMs, (Wait-QuickLookOpen $hwnd $layout $base $expected0 $failureDir $baselineShot $context))
                                [void][AlbumenUiWin32]::SendKey(0x20, $true); $spaceDown = $false
                                $closeMs = [Math]::Max($closeMs, (Wait-QuickLookClosed $hwnd $layout $base $failureDir $baselineShot $context))
                            }
                            'switch-photo-while-holding' {
                                Set-WindowInFront $hwnd
                                Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
                                Start-Sleep -Milliseconds 80
                                $base = Read-QuickSample $ci $layout
                                if (-not [AlbumenUiWin32]::SendKey(0x20, $false)) { throw 'SendInput Space down failed' }
                                $spaceDown = $true
                                $openMs = [Math]::Max($openMs, (Wait-QuickLookOpen $hwnd $layout $base $expected0 $failureDir $baselineShot $context))
                                # A tile behind the panel is not a new hover target.
                                Move-ClientPointer $ci ($ci.LogicalW / 2) ($ci.LogicalH / 2)
                                Start-Sleep -Milliseconds 220
                                if (-not (Test-PhotoSampleOpen (Read-QuickSample $ci $layout) $base $expected0)) { throw 'Panel retargeted the hidden photo' }
                                # Point at the exposed outer edge of the last tile in this row.
                                $last = $layout.Columns - 1
                                $expectedEdge = [double[]]@($palette[$last, 0], $palette[$last, 1], $palette[$last, 2])
                                Move-ClientPointer $ci ($ci.LogicalW - 36) $layout.Tile0Y
                                $switchMs = [Math]::Max($switchMs, (Wait-QuickLookOpen $hwnd $layout $base $expectedEdge $failureDir $baselineShot $context))
                                [void][AlbumenUiWin32]::SendKey(0x20, $true); $spaceDown = $false
                                $closeMs = [Math]::Max($closeMs, (Wait-QuickLookClosed $hwnd $layout $base $failureDir $baselineShot $context))
                            }
                            'album-click-then-space' {
                                Set-WindowInFront $hwnd
                                $albumY = if (($iter % 2) -eq 1) { $layout.FirstAlbumY } else { $layout.SecondAlbumY }
                                Invoke-ClientClick $ci 100.0 $albumY
                                # Hovering the sidebar row itself intentionally opens the album-contents
                                # panel, so place the pointer on a photo of the opened album before Space.
                                Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
                                $base = $albumBase[$albumY]
                                if (-not [AlbumenUiWin32]::SendKey(0x20, $false)) { throw 'SendInput Space down failed' }
                                $spaceDown = $true
                                $openMs = [Math]::Max($openMs, (Wait-QuickLookOpen $hwnd $layout $base $null $failureDir $baselineShot $context))
                                [void][AlbumenUiWin32]::SendKey(0x20, $true); $spaceDown = $false
                                try {
                                    $closeMs = [Math]::Max($closeMs, (Wait-QuickLookClosed $hwnd $layout $base $failureDir $baselineShot $context))
                                } catch {
                                    Write-Host "After the look: $([AlbumenUiWin32]::InputState($hwnd))"
                                    Move-ClientPointer $ci ($layout.Tile0X + 5.0) $layout.Tile0Y
                                    Start-Sleep -Milliseconds 400
                                    Save-WindowImage $hwnd (Join-Path $failureDir 'after-moving.png')
                                    Invoke-ClientClick $ci 100.0 $albumY
                                    Start-Sleep -Milliseconds 1000
                                    $again = Test-ColorClose (Read-QuickSample $ci $layout).Center $base.Center 24.0
                                    Write-Host "Another click opens the album: $again"
                                    throw
                                }
                            }
                            'scroll-then-space-no-move' {
                                Set-WindowInFront $hwnd
                                Move-ClientPointer $ci $layout.Tile1X ($layout.Tile0Y + 20.0)
                                Start-Sleep -Milliseconds 60
                                for ($w = 0; $w -lt 3; $w++) { [void][AlbumenUiWin32]::SendMouse(0x0800, -120); Start-Sleep -Milliseconds 40 }
                                Start-Sleep -Milliseconds 700
                                for ($adjust = 0; $adjust -lt 5; $adjust++) {
                                    $under = Read-PatchMean $ci $layout.Tile1X ($layout.Tile0Y + 20.0) 25
                                    if ((Get-ColorSpread $under) -gt 60.0) { break }
                                    [void][AlbumenUiWin32]::SendMouse(0x0800, -120)
                                    Start-Sleep -Milliseconds 450
                                }
                                # No pointer movement from here until Space is released.
                                $base = Read-QuickSample $ci $layout
                                if (-not [AlbumenUiWin32]::SendKey(0x20, $false)) { throw 'SendInput Space down failed' }
                                $spaceDown = $true
                                $openMs = [Math]::Max($openMs, (Wait-QuickLookOpen $hwnd $layout $base $null $failureDir $baselineShot $context))
                                [void][AlbumenUiWin32]::SendKey(0x20, $true); $spaceDown = $false
                                $closeMs = [Math]::Max($closeMs, (Wait-QuickLookClosed $hwnd $layout $base $failureDir $baselineShot $context))
                            }
                            'switch-window-back-space' {
                                Move-ClientPointer $ci $layout.Tile0X $layout.Tile0Y
                                Start-Sleep -Milliseconds 60
                                Set-WindowInFront $otherHwnd
                                Start-Sleep -Milliseconds 180
                                Set-WindowInFront $hwnd
                                Start-Sleep -Milliseconds 200
                                $front = [AlbumenUiWin32]::GetForegroundWindow()
                                if ($front -ne $hwnd) { Set-WindowInFront $hwnd }
                                $ci = Get-WindowClientInfo $hwnd
                                $base = Read-QuickSample $ci $layout
                                if (-not [AlbumenUiWin32]::SendKey(0x20, $false)) { throw 'SendInput Space down failed' }
                                $spaceDown = $true
                                $openMs = [Math]::Max($openMs, (Wait-QuickLookOpen $hwnd $layout $base $expected0 $failureDir $baselineShot $context))
                                [void][AlbumenUiWin32]::SendKey(0x20, $true); $spaceDown = $false
                                $closeMs = [Math]::Max($closeMs, (Wait-QuickLookClosed $hwnd $layout $base $failureDir $baselineShot $context))
                            }
                        }
                    } finally {
                        if ($spaceDown) { [void][AlbumenUiWin32]::SendKey(0x20, $true) }
                    }
                }

                $line = "$seq 10/10 pixel-verified: max open=${openMs}ms, max switch=${switchMs}ms, max close=${closeMs}ms"
                Write-Output $line
                if ($env:GITHUB_STEP_SUMMARY) { $line | Out-File -FilePath $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8 }
                $allLatencies[$seq] = $line
            } catch {
                Write-Host "At the failure: $([AlbumenUiWin32]::InputState($hwnd))"
                $failShot = Join-Path $failureDir ($seq + '-iteration-aborted-state.png')
                try { Save-WindowImage $hwnd $failShot } catch { Write-Warning $_ }
                throw
            } finally {
                if ($otherProc) {
                    try {
                        [void][AlbumenUiWin32]::PostMessage($otherHwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
                        if (-not $otherProc.WaitForExit(3000)) { Stop-Process -Id $otherProc.Id -Force -ErrorAction SilentlyContinue }
                    } catch { Write-Warning $_ }
                    $otherProc.Dispose()
                }
                Close-IsolatedAppInstance $inst
            }
        }
    } finally {
        $env:LOCALAPPDATA = $oldLocalAppData
        try { Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction Stop } catch { Write-Warning $_ }
    }
}

if (Set-RoomForWindow) {
    Invoke-Check 'repeated maximize and restore' {
        Invoke-AlbumenCheck -Options '--smoke-resize', '--items', '100000' -ExpectedOutput 'smoke test: ok'
        Invoke-AlbumenCheck -Options '--smoke-resize', '--items', '100000', '--renderer', 'software' -ExpectedOutput 'smoke test: ok .*renderer=software'
    }
    Invoke-Check 'Quick Look' { Test-AlbumenSpaceQuickLook -SourceExe $exe }
} else {
    Write-Output 'SKIPPED Quick Look: the window does not fit on this screen.'
}

if ($Benchmark) {
    $report = Invoke-AlbumenCheck -Options '--bench-grid' -ExpectedOutput 'bench-grid: .*avg_fps='
    Write-Output $report
    if ($env:GITHUB_STEP_SUMMARY) {
        $report | Out-File -FilePath $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
    }
}

if ($env:ALBUMEN_ZOOM_FRAMES) {
    Add-Type -AssemblyName System.Drawing
    foreach ($shape in @('6944x9280','9280x6944')) {
        $w,$h = $shape.Split('x')
        $image = [System.Drawing.Bitmap]::new([int]$w,[int]$h)
        $brush = [System.Drawing.Graphics]::FromImage($image)
        $path = Join-Path $env:ALBUMEN_ZOOM_FRAMES "$shape.jpg"
        try {
            $brush.Clear([System.Drawing.Color]::Orange)
            $image.Save($path,[System.Drawing.Imaging.ImageFormat]::Jpeg)
        } finally {
            $brush.Dispose()
            $image.Dispose()
        }
        foreach ($backend in @('default','software')) {
            $env:ALBUMEN_TEST_ZOOM = Join-Path $env:ALBUMEN_ZOOM_FRAMES "$shape-$backend"
            New-Item -ItemType Directory -Path $env:ALBUMEN_TEST_ZOOM -Force | Out-Null
            $options = @('--smoke-test')
            if ($backend -eq 'software') { $options += @('--renderer','software') }
            $options += '"' + $path + '"'
            Invoke-AlbumenCheck -Options $options -ExpectedOutput 'smoke test: ok'
        }
    }
}

if ($failures.Count -gt 0) { throw "$($failures.Count) checks failed:`n$($failures -join "`n")" }
