# Shared Win32 real-input and screen-pixel helpers for test_windows.ps1 and
# test_windows_pictures.ps1. Dot-sourcing this file defines types and functions only.
if (-not ('AlbumenUiWin32' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Threading;

public static class AlbumenUiWin32 {
    [StructLayout(LayoutKind.Sequential)]
    public struct POINT { public int X, Y; }

    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }

    [StructLayout(LayoutKind.Sequential)]
    public struct MOUSEINPUT {
        public int dx, dy;
        public uint mouseData, dwFlags, time;
        public IntPtr dwExtraInfo;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct KEYBDINPUT {
        public ushort wVk, wScan;
        public uint dwFlags, time;
        public IntPtr dwExtraInfo;
    }

    [StructLayout(LayoutKind.Explicit)]
    public struct INPUTUNION {
        [FieldOffset(0)] public MOUSEINPUT mi;
        [FieldOffset(0)] public KEYBDINPUT ki;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct INPUT {
        public uint type;
        public INPUTUNION u;
    }

    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern int GetSystemMetrics(int index);
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr hWnd, ref POINT point);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr hWnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr hWnd, int x, int y, int w, int h, bool repaint);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int cmd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint fromThread, uint toThread, bool attach);
    [DllImport("user32.dll")] public static extern IntPtr SetActiveWindow(IntPtr hWnd);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] private static extern uint SendInput(uint count, INPUT[] inputs, int cbSize);
    [DllImport("user32.dll")] private static extern bool EnumWindows(EnumProc callback, IntPtr extra);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr hWnd);
    private delegate bool EnumProc(IntPtr hWnd, IntPtr extra);

    public static IntPtr VisibleWindowForPid(uint targetPid) {
        IntPtr found = IntPtr.Zero;
        EnumWindows(delegate(IntPtr hWnd, IntPtr extra) {
            uint pid;
            GetWindowThreadProcessId(hWnd, out pid);
            if (pid == targetPid && IsWindowVisible(hWnd)) {
                found = hWnd;
                return false;
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetClassName(IntPtr hWnd, System.Text.StringBuilder name, int max);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetWindowText(IntPtr hWnd, System.Text.StringBuilder text, int max);

    // Every top-level window of a process, one per line.
    public static string WindowsOf(uint targetPid) {
        var all = new System.Text.StringBuilder();
        EnumWindows(delegate(IntPtr hWnd, IntPtr extra) {
            uint pid;
            GetWindowThreadProcessId(hWnd, out pid);
            if (pid == targetPid) {
                var name = new System.Text.StringBuilder(128);
                var text = new System.Text.StringBuilder(128);
                RECT r;
                GetClassName(hWnd, name, 128);
                GetWindowText(hWnd, text, 128);
                GetWindowRect(hWnd, out r);
                all.AppendFormat("  0x{0:x} visible={1} class={2} title={3} at {4},{5} size {6}x{7}\n", hWnd.ToInt64(),
                    IsWindowVisible(hWnd), name, text, r.Left, r.Top, r.Right - r.Left, r.Bottom - r.Top);
            }
            return true;
        }, IntPtr.Zero);
        return all.ToString();
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct GUITHREADINFO {
        public int cbSize, flags;
        public IntPtr hwndActive, hwndFocus, hwndCapture, hwndMenuOwner, hwndMoveSize, hwndCaret;
        public RECT rcCaret;
    }
    [DllImport("user32.dll")] private static extern bool GetGUIThreadInfo(uint thread, ref GUITHREADINFO info);
    [DllImport("user32.dll")] private static extern bool GetCursorPos(out POINT point);
    [DllImport("user32.dll")] private static extern short GetAsyncKeyState(int key);

    // Who has the mouse and the keyboard, for a click that had no effect.
    public static string InputState(IntPtr hWnd) {
        uint pid;
        uint thread = GetWindowThreadProcessId(hWnd, out pid);
        var info = new GUITHREADINFO();
        info.cbSize = Marshal.SizeOf(typeof(GUITHREADINFO));
        GetGUIThreadInfo(thread, ref info);
        POINT at;
        GetCursorPos(out at);
        return string.Format("window=0x{0:x} foreground=0x{1:x} active=0x{2:x} focus=0x{3:x} capture=0x{4:x} pointer={5},{6} left-button={7} space={8}",
            hWnd.ToInt64(), GetForegroundWindow().ToInt64(), info.hwndActive.ToInt64(), info.hwndFocus.ToInt64(),
            info.hwndCapture.ToInt64(), at.X, at.Y, GetAsyncKeyState(1) < 0, GetAsyncKeyState(0x20) < 0);
    }

    public static bool SendMouse(uint flags, int data) {
        INPUT[] batch = new INPUT[1];
        batch[0].type = 0;
        batch[0].u.mi.dwFlags = flags;
        batch[0].u.mi.mouseData = unchecked((uint)data);
        return SendInput(1, batch, Marshal.SizeOf(typeof(INPUT))) == 1;
    }

    public static bool SendKey(ushort vk, bool up) {
        INPUT[] batch = new INPUT[1];
        batch[0].type = 1;
        batch[0].u.ki.wVk = vk;
        batch[0].u.ki.dwFlags = up ? 2u : 0u;
        return SendInput(1, batch, Marshal.SizeOf(typeof(INPUT))) == 1;
    }

    public static bool ClickScreen(int x, int y) {
        if (!SetCursorPos(x, y)) return false;
        Thread.Sleep(30);
        bool down = SendMouse(0x0002, 0);
        Thread.Sleep(20);
        bool up = SendMouse(0x0004, 0);
        return down && up;
    }

    public static bool ForceForeground(IntPtr hWnd) {
        if (hWnd == IntPtr.Zero) return false;
        if (IsIconic(hWnd)) ShowWindow(hWnd, 9);
        uint pid;
        uint otherThread = GetWindowThreadProcessId(GetForegroundWindow(), out pid);
        uint me = GetCurrentThreadId();
        AttachThreadInput(me, otherThread, true);
        SetForegroundWindow(hWnd);
        BringWindowToTop(hWnd);
        SetActiveWindow(hWnd);
        AttachThreadInput(me, otherThread, false);
        Thread.Sleep(60);
        return GetForegroundWindow() == hWnd;
    }

    public static double[] MeanBgr(byte[] bgr, int stride, int width, int height) {
        double sr = 0, sg = 0, sb = 0;
        for (int y = 0; y < height; y++) {
            int row = y * stride;
            for (int x = 0; x < width; x++) {
                int p = row + x * 3;
                sb += bgr[p];
                sg += bgr[p + 1];
                sr += bgr[p + 2];
            }
        }
        double n = width * height;
        return new double[] { sr / n, sg / n, sb / n };
    }
}
'@
}

function Get-VividColor {
    param([int] $Index)
    $h = ($Index * 137.508) % 360.0
    $s = 0.82
    $v = 0.95
    $c = $v * $s
    $x = $c * (1 - [Math]::Abs((($h / 60.0) % 2) - 1))
    $m = $v - $c
    $sector = [int][Math]::Floor($h / 60.0) % 6
    switch ($sector) {
        0 { $rgb = @($c, $x, 0) }
        1 { $rgb = @($x, $c, 0) }
        2 { $rgb = @(0, $c, $x) }
        3 { $rgb = @(0, $x, $c) }
        4 { $rgb = @($x, 0, $c) }
        default { $rgb = @($c, 0, $x) }
    }
    return [int[]]@([Math]::Round(($rgb[0] + $m) * 255), [Math]::Round(($rgb[1] + $m) * 255), [Math]::Round(($rgb[2] + $m) * 255))
}

function Get-GridLayout {
    param([double] $WidthLogical, [double] $HeightLogical, [bool] $PaneOpen = $true, [double] $Scale = 1.0)
    if ($WidthLogical -ge 1008) {
        $sidebar = if ($PaneOpen) { 248.0 } else { 48.0 }
    } elseif ($WidthLogical -ge 641) {
        $sidebar = 48.0
    } else {
        $sidebar = 0.0
    }
    $contentTop = 48.0 + $(if ($HeightLogical -lt 360) { 44.0 } else { 56.0 })
    $minTile = 160.0
    $gap = 4.0
    $usable = [Math]::Max($minTile, ($WidthLogical - $sidebar) - 40.0)
    $columns = [int][Math]::Floor(($usable + $gap) / ($minTile + $gap))
    $rawTile = ($usable - $gap * ($columns - 1)) / $columns
    $tile = [Math]::Floor($rawTile * $Scale) / $Scale
    $stride = $tile + $gap
    return [pscustomobject]@{
        SidebarWidth  = $sidebar
        ContentTop    = $contentTop
        Columns       = $columns
        Tile          = $tile
        Stride        = $stride
        Tile0X        = $sidebar + 20.0 + $tile / 2.0
        Tile0Y        = $contentTop + 40.0 + $tile / 2.0
        Tile1X        = $sidebar + 20.0 + $stride + $tile / 2.0
        ScrimLeftX    = 48.0
        ScrimRightX   = $WidthLogical - 24.0
        ScrimY        = [Math]::Min(430.0, $HeightLogical - 120.0)
        FirstAlbumY   = 185.0
        SecondAlbumY  = 218.0
    }
}

# The window that the app keeps. Without a graphics driver, the first one is replaced as soon as
# the app has found that out, and whatever is sent to it is lost.
function Wait-AppWindow {
    param($Process, [double] $TimeoutSec = 15.0)
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSec)
    $last = [IntPtr]::Zero
    $since = [DateTime]::UtcNow
    while ([DateTime]::UtcNow -lt $deadline) {
        $Process.Refresh()
        if ($Process.HasExited) { throw "Albumen exited early with $($Process.ExitCode)" }
        $now = [AlbumenUiWin32]::VisibleWindowForPid([uint32]$Process.Id)
        if ($now -ne $last) {
            $last = $now
            $since = [DateTime]::UtcNow
        } elseif ($now -ne [IntPtr]::Zero -and ([DateTime]::UtcNow - $since).TotalMilliseconds -ge 600) {
            return $now
        }
        Start-Sleep -Milliseconds 50
    }
    throw "Window did not appear within $TimeoutSec s"
}

# The pixels of a window can only be read while all of it is on the screen. The machines of GitHub
# start with 1024x768.
function Set-RoomForWindow {
    Add-Type -AssemblyName System.Windows.Forms
    $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    if ($bounds.Width -lt 1240 -and $env:GITHUB_ACTIONS -and (Get-Command Set-DisplayResolution -ErrorAction SilentlyContinue)) {
        Set-DisplayResolution -Width 1920 -Height 1080 -Force | Out-Null
        Start-Sleep -Seconds 2
    }
    $width = [AlbumenUiWin32]::GetSystemMetrics(0)
    $height = [AlbumenUiWin32]::GetSystemMetrics(1)
    Write-Host "The screen has ${width}x${height} pixels."
    return ($width -ge 1240 -and $height -ge 840)
}

function Get-WindowClientInfo {
    param([IntPtr] $Hwnd)
    $rect = New-Object AlbumenUiWin32+RECT
    [void][AlbumenUiWin32]::GetClientRect($Hwnd, [ref] $rect)
    $pt = New-Object AlbumenUiWin32+POINT
    $pt.X = 0; $pt.Y = 0
    [void][AlbumenUiWin32]::ClientToScreen($Hwnd, [ref] $pt)
    $dpi = [AlbumenUiWin32]::GetDpiForWindow($Hwnd)
    $scale = if ($dpi -gt 0) { $dpi / 96.0 } else { 1.0 }
    $w = $rect.Right - $rect.Left
    $h = $rect.Bottom - $rect.Top
    return [pscustomobject]@{
        ScreenX = $pt.X
        ScreenY = $pt.Y
        PixelW  = $w
        PixelH  = $h
        LogicalW = $w / $scale
        LogicalH = $h / $scale
        Scale   = $scale
    }
}

function ConvertTo-ScreenPoint {
    param($ClientInfo, [double] $LogicalX, [double] $LogicalY)
    return [pscustomobject]@{
        X = [int][Math]::Round($ClientInfo.ScreenX + $LogicalX * $ClientInfo.Scale)
        Y = [int][Math]::Round($ClientInfo.ScreenY + $LogicalY * $ClientInfo.Scale)
    }
}

function Get-ColorSpread {
    param($Rgb)
    $min = [Math]::Min($Rgb[0], [Math]::Min($Rgb[1], $Rgb[2]))
    $max = [Math]::Max($Rgb[0], [Math]::Max($Rgb[1], $Rgb[2]))
    return $max - $min
}

function Test-ScrimDimmed {
    param($BaseMean, $CurMean)
    $baseAvg = ($BaseMean[0] + $BaseMean[1] + $BaseMean[2]) / 3.0
    $curAvg = ($CurMean[0] + $CurMean[1] + $CurMean[2]) / 3.0
    # In the dark theme there is less to lose.
    return (($baseAvg - $curAvg) -ge [Math]::Min(20.0, $baseAvg * 0.2) -and $curAvg -le $baseAvg * 0.78)
}

function Test-ScrimRestored {
    param($BaseMean, $CurMean)
    for ($i = 0; $i -lt 3; $i++) {
        if ([Math]::Abs($BaseMean[$i] - $CurMean[$i]) -gt 14.0) { return $false }
    }
    return $true
}

function Test-ColorClose {
    param($A, $B, [double] $Tolerance = 40.0)
    for ($i = 0; $i -lt 3; $i++) {
        if ([Math]::Abs($A[$i] - $B[$i]) -gt $Tolerance) { return $false }
    }
    return $true
}

function Test-PhotoQuickLookPixels {
    param($CenterMean, $BaseScrimL, $CurScrimL, $BaseScrimR, $CurScrimR, $ExpectedCenter = $null)
    if (-not (Test-ScrimDimmed $BaseScrimL $CurScrimL)) { return $false }
    if (-not (Test-ScrimDimmed $BaseScrimR $CurScrimR)) { return $false }
    if ((Get-ColorSpread $CenterMean) -lt 60.0) { return $false }
    if ($null -ne $ExpectedCenter -and -not (Test-ColorClose $CenterMean $ExpectedCenter 42.0)) { return $false }
    return $true
}

function Test-GridClosedPixels {
    param($BaseCenter, $CurCenter, $BaseScrimL, $CurScrimL, $BaseScrimR, $CurScrimR)
    if (-not (Test-ScrimRestored $BaseScrimL $CurScrimL)) { return $false }
    if (-not (Test-ScrimRestored $BaseScrimR $CurScrimR)) { return $false }
    return Test-ColorClose $CurCenter $BaseCenter 24.0
}

function Test-InteriorPhotoColor {
    param($Color, $Reference)
    if ((Get-ColorSpread $Color) -lt 60.0) { return $false }
    return Test-ColorClose $Reference $Color 45.0
}

function Test-PhotoSampleOpen {
    param($Sample, $Base, $ExpectedCenter = $null)
    if (-not (Test-ScrimDimmed $Base.ScrimL $Sample.ScrimL)) { return $false }
    if (-not (Test-ScrimDimmed $Base.ScrimR $Sample.ScrimR)) { return $false }
    if (-not (Test-InteriorPhotoColor $Sample.Center $Sample.Center)) { return $false }
    if (-not (Test-InteriorPhotoColor $Sample.InnerL $Sample.Center)) { return $false }
    if (-not (Test-InteriorPhotoColor $Sample.InnerR $Sample.Center)) { return $false }
    if ($null -ne $ExpectedCenter -and -not (Test-ColorClose $Sample.Center $ExpectedCenter 42.0)) { return $false }
    return $true
}

function Test-PhotoSampleClosed {
    param($Sample, $Base)
    if (-not (Test-ScrimRestored $Base.ScrimL $Sample.ScrimL)) { return $false }
    if (-not (Test-ScrimRestored $Base.ScrimR $Sample.ScrimR)) { return $false }
    return Test-ColorClose $Sample.Center $Base.Center 24.0
}

function Move-ClientPointer {
    param($ClientInfo, [double] $LogicalX, [double] $LogicalY)
    $p = ConvertTo-ScreenPoint $ClientInfo $LogicalX $LogicalY
    [void][AlbumenUiWin32]::SetCursorPos($p.X, $p.Y)
}

function Invoke-ClientClick {
    param($ClientInfo, [double] $LogicalX, [double] $LogicalY)
    $p = ConvertTo-ScreenPoint $ClientInfo $LogicalX $LogicalY
    [void][AlbumenUiWin32]::ClickScreen($p.X, $p.Y)
}

function Read-QuickSample {
    param($ClientInfo, $Layout)
    $cx = $ClientInfo.LogicalW / 2.0
    $cy = $ClientInfo.LogicalH / 2.0
    return [pscustomobject]@{
        Center = Read-PatchMean $ClientInfo $cx $cy 25
        InnerL = Read-PatchMean $ClientInfo ($cx - 200.0) $cy 25
        InnerR = Read-PatchMean $ClientInfo ($cx + 200.0) $cy 25
        ScrimL = Read-PatchMean $ClientInfo $Layout.ScrimLeftX $Layout.ScrimY 25
        ScrimR = Read-PatchMean $ClientInfo $Layout.ScrimRightX $Layout.ScrimY 25
    }
}

function Read-PatchMean {
    param($ClientInfo, [double] $LogicalX, [double] $LogicalY, [int] $Size = 25)
    $p = ConvertTo-ScreenPoint $ClientInfo $LogicalX $LogicalY
    $bmp = New-Object System.Drawing.Bitmap($Size, $Size)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    try {
        $g.CopyFromScreen($p.X - [int]($Size / 2), $p.Y - [int]($Size / 2), 0, 0, (New-Object System.Drawing.Size($Size, $Size)))
        $data = $bmp.LockBits((New-Object System.Drawing.Rectangle(0, 0, $Size, $Size)), [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
        try {
            $bytes = New-Object byte[] ($data.Stride * $Size)
            [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $bytes, 0, $bytes.Length)
            return ,[AlbumenUiWin32]::MeanBgr($bytes, $data.Stride, $Size, $Size)
        } finally {
            $bmp.UnlockBits($data)
        }
    } finally {
        $g.Dispose()
        $bmp.Dispose()
    }
}

function Save-WindowImage {
    param([IntPtr] $Hwnd, [string] $Path)
    $ci = Get-WindowClientInfo $Hwnd
    New-Item -ItemType Directory -Path (Split-Path -Parent $Path) -Force | Out-Null
    $bmp = New-Object System.Drawing.Bitmap($ci.PixelW, $ci.PixelH)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    try {
        $g.CopyFromScreen($ci.ScreenX, $ci.ScreenY, 0, 0, (New-Object System.Drawing.Size($ci.PixelW, $ci.PixelH)))
        $bmp.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png)
    } finally {
        $g.Dispose()
        $bmp.Dispose()
    }
}

function Format-MeanRgb {
    param($Mean)
    return ('{0:N0},{1:N0},{2:N0}' -f $Mean[0], $Mean[1], $Mean[2])
}

function Start-IsolatedAppInstance {
    param([string] $SourceExe, [string] $ParentDir, [string] $PhotoRoot, [string] $Theme = 'light', [string[]] $ExtraArgs = @())
    $runDir = Join-Path $ParentDir ('portable-' + [guid]::NewGuid().ToString('N'))
    $dataDir = Join-Path $runDir 'data'
    New-Item -ItemType Directory -Path $dataDir -Force | Out-Null
    $runExe = Join-Path $runDir 'albumen.exe'
    Copy-Item -LiteralPath $SourceExe -Destination $runExe
    [System.IO.File]::WriteAllText((Join-Path $runDir 'portable.txt'), 'portable', [System.Text.UTF8Encoding]::new($false))
    $tomlRoot = $PhotoRoot.Replace('\', '\\').Replace('"', '\"')
    $config = @(
        'schema_version = 1'
        'locale = "en"'
        ('theme_mode = "' + $Theme + '"')
        'animations = "on"'
        'viewer_background = "dark"'
        'library_roots = ["' + $tomlRoot + '"]'
        'all_local_disks_authorized = false'
        'auto_scan = "live"'
        'check_updates_on_startup = false'
    ) -join "`n"
    [System.IO.File]::WriteAllText((Join-Path $dataDir 'config.toml'), $config, [System.Text.UTF8Encoding]::new($false))
    $p = Start-Process -FilePath $runExe -WorkingDirectory $runDir -ArgumentList (@('--theme', $Theme) + $ExtraArgs) -PassThru `
        -RedirectStandardError (Join-Path $runDir 'stderr.log') -RedirectStandardOutput (Join-Path $runDir 'stdout.log')
    $handle = Wait-AppWindow -Process $p
    [void][AlbumenUiWin32]::ForceForeground($handle)
    $ci = Get-WindowClientInfo $handle
    [void][AlbumenUiWin32]::MoveWindow($handle, 40, 40, $ci.PixelW, $ci.PixelH, $true)
    Start-Sleep -Milliseconds 150
    [void][AlbumenUiWin32]::ForceForeground($handle)
    return [pscustomobject]@{ Process = $p; Handle = $handle; RunDir = $runDir }
}

function Write-AppTrace {
    param($Instance, [int] $Lines = 120)
    $path = Join-Path $Instance.RunDir 'stderr.log'
    try {
        $stream = [System.IO.File]::Open($path, 'Open', 'Read', 'ReadWrite')
        $text = (New-Object System.IO.StreamReader($stream)).ReadToEnd()
        $stream.Dispose()
        Write-Host "--- the last things the app has heard"
        $text -split "`n" | Select-Object -Last $Lines | ForEach-Object { Write-Host $_.TrimEnd() }
        Write-Host '---'
    } catch { Write-Warning $_ }
}

function Close-IsolatedAppInstance {
    param($Instance)
    if ($null -eq $Instance) { return }
    $p = $Instance.Process
    try {
        [void][AlbumenUiWin32]::SendKey(0x20, $true)
        $p.Refresh()
        if (-not $p.HasExited) {
            [void][AlbumenUiWin32]::PostMessage($Instance.Handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
            if (-not $p.WaitForExit(5000)) {
                & taskkill.exe /PID $p.Id /T /F 2>$null | Out-Null
                [void]$p.WaitForExit(5000)
            }
        }
    } catch { Write-Warning $_ }
    finally { $p.Dispose() }
}

function Wait-AlbumenGridReady {
    param($Handle, [double] $TimeoutSec = 25.0)
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSec)
    while ([DateTime]::UtcNow -lt $deadline) {
        $ci = Get-WindowClientInfo $Handle
        $layout = Get-GridLayout $ci.LogicalW $ci.LogicalH $true $ci.Scale
        $t0 = Read-PatchMean $ci $layout.Tile0X $layout.Tile0Y 21
        $t1 = Read-PatchMean $ci $layout.Tile1X $layout.Tile0Y 21
        if ((Get-ColorSpread $t0) -gt 60.0 -and (Get-ColorSpread $t1) -gt 60.0) { return $true }
        Start-Sleep -Milliseconds 200
    }
    return $false
}
