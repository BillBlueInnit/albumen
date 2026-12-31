# Windows GUI processes can outlive a direct invocation in PowerShell.
param(
    [Parameter(Mandatory)][string] $Executable,
    [switch] $Benchmark
)

$ErrorActionPreference = 'Stop'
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

        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        $handle = [IntPtr]::Zero
        while ([DateTime]::UtcNow -lt $deadline) {
            $process.Refresh()
            if ($process.HasExited) { break }
            $handle = $process.MainWindowHandle
            if ($handle -ne [IntPtr]::Zero) { break }
            Start-Sleep -Milliseconds 50
        }
        if ($handle -eq [IntPtr]::Zero) {
            throw "Window did not appear for run in $root"
        }
        if ($ScanRoot) {
            # start_content() starts the scan after the window is on screen.
            Start-Sleep -Milliseconds 250
        }

        $childIds = @(Get-ChildProcessIds -ParentId $process.Id)
        $posted = [AlbumenWindowTest]::PostMessage($handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
        $exited = $process.WaitForExit(5000)
        if (-not $exited) {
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
