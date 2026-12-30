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
