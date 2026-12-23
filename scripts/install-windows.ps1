# sensed Windows installer (run from an extracted release archive or repo root)
param(
    [switch]$Uninstall,
    [switch]$NoStartupShortcut
)

$ErrorActionPreference = "Stop"

$InstallRoot = Join-Path $env:LOCALAPPDATA "sensed"
$BinDir = Join-Path $InstallRoot "bin"
$ConfigDir = Join-Path $env:APPDATA "sensed"
$ProfilesDir = Join-Path $ConfigDir "profiles"
$StartupShortcut = Join-Path ([Environment]::GetFolderPath("Startup")) "sensed-tray.lnk"

if ($Uninstall) {
    Get-Process sensed-tray, sensed -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    if (Test-Path $StartupShortcut) { Remove-Item $StartupShortcut -Force }
    if (Test-Path $BinDir) { Remove-Item $BinDir -Recurse -Force }
    Write-Host "Removed sensed binaries and startup shortcut. Config kept at $ConfigDir"
    exit 0
}

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RootDir = Split-Path -Parent $ScriptDir

$SourceBin = if (Test-Path (Join-Path $RootDir "bin\sensed.exe")) {
    Join-Path $RootDir "bin"
} elseif (Test-Path (Join-Path $RootDir "target\release\sensed.exe")) {
    Join-Path $RootDir "target\release"
} else {
    throw "Could not find sensed.exe. Run from an extracted release zip or build with 'cargo build --release --workspace'."
}

New-Item -ItemType Directory -Force $BinDir, $ProfilesDir | Out-Null
foreach ($exe in @("sensed.exe", "sensed-run.exe", "sensed-tray.exe")) {
    $src = Join-Path $SourceBin $exe
    if (Test-Path $src) {
        Copy-Item $src (Join-Path $BinDir $exe) -Force
    }
}

$ExampleCfg = Join-Path $RootDir "examples\config.toml"
$TargetCfg = Join-Path $ConfigDir "config.toml"
if ((Test-Path $ExampleCfg) -and -not (Test-Path $TargetCfg)) {
    Copy-Item $ExampleCfg $TargetCfg
}
$ExampleProfiles = Join-Path $RootDir "examples\profiles"
if (Test-Path $ExampleProfiles) {
    Get-ChildItem $ExampleProfiles -Filter "*.toml" | ForEach-Object {
        $dst = Join-Path $ProfilesDir $_.Name
        if (-not (Test-Path $dst)) { Copy-Item $_.FullName $dst }
    }
}

# Check required/recommended companion drivers
$UsbipPaths = @(
    "C:\Program Files\USBip\usbip.exe",
    "C:\Program Files\usbip-win2\usbip.exe",
    "C:\Program Files (x86)\USBip\usbip.exe"
)
$UsbipFound = (Get-Command usbip.exe -ErrorAction SilentlyContinue) -or ($UsbipPaths | Where-Object { Test-Path $_ })
if (-not $UsbipFound) {
    Write-Warning "usbip-win2 not detected! Install the signed usbip-win2 driver so games see a virtual DualSense controller."
}

$HidHideCli = "C:\Program Files\Nefarius Software Solutions\HidHide\x64\HidHideCLI.exe"
if (-not (Test-Path $HidHideCli)) {
    Write-Warning "HidHide not detected (optional, recommended to hide the physical Xbox controller so games do not see double input)."
}

if (-not $NoStartupShortcut) {
    $WshShell = New-Object -ComObject WScript.Shell
    $Shortcut = $WshShell.CreateShortcut($StartupShortcut)
    $Shortcut.TargetPath = Join-Path $BinDir "sensed-tray.exe"
    $Shortcut.WorkingDirectory = $BinDir
    $Shortcut.Description = "sensed DualSense bridge tray indicator"
    $Shortcut.Save()
    Write-Host "Added Startup shortcut: $StartupShortcut"
}

Write-Host ""
Write-Host "Installed sensed to $BinDir"
Write-Host "Config directory: $ConfigDir"
Write-Host "Run diagnostics:  & '$BinDir\sensed.exe' diagnose"
Write-Host "Start tray:       & '$BinDir\sensed-tray.exe'"
