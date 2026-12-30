# Git Bash + MSVC. The caller owns the temporary directory.
param(
    [Parameter(Mandatory)][string] $OutputDir,
    [Parameter(Mandatory)][string] $LibraryDir
)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath "$PSScriptRoot\..").Path
if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue)) {
    $locator = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $locator -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { throw 'Visual Studio C++ tools are required' }
    Import-Module "$vs\Common7\Tools\Microsoft.VisualStudio.DevShell.dll"
    Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments '-arch=x64 -host_arch=x64'
}

Add-Type -AssemblyName System.Drawing
Push-Location -LiteralPath $OutputDir
try {
    $sample = [System.Drawing.Bitmap]::new(32, 16)
    try { $sample.Save("$OutputDir\sample.png", [System.Drawing.Imaging.ImageFormat]::Png) }
    finally { $sample.Dispose() }
    $include = "/I$root\crates\metadata-ffi\include"
    & cl.exe /nologo /W4 /WX /MD /std:c11 $include "$root\scripts\metadata_abi.c" "$LibraryDir\albumen_metadata_ffi.dll.lib" /Fe:c-reader.exe
    if ($LASTEXITCODE -ne 0) { throw 'C consumer build failed' }
    & cl.exe /nologo /W4 /WX /MD /EHsc /std:c++17 $include "$root\scripts\metadata_abi.cpp" "$LibraryDir\albumen_metadata_ffi.lib" /Fe:cpp-editor.exe /link advapi32.lib bcrypt.lib ntdll.lib userenv.lib ws2_32.lib kernel32.lib synchronization.lib
    if ($LASTEXITCODE -ne 0) { throw 'C++ consumer build failed' }
    Copy-Item -LiteralPath "$LibraryDir\albumen_metadata_ffi.dll" -Destination .
    & .\c-reader.exe sample.png
    if ($LASTEXITCODE -ne 0) { throw 'C reader failed' }
    & .\cpp-editor.exe sample.png
    if ($LASTEXITCODE -ne 0) { throw 'C++ editor failed' }
    Write-Output 'Metadata C dynamic and C++17 static consumers passed (MSVC)'
} finally {
    Pop-Location
}
