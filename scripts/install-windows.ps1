# sensed Windows installer (double-click install.cmd or run in PowerShell)
param(
    [switch]$Uninstall,
    [switch]$SkipDrivers,
    [switch]$SkipHidHide,
    [switch]$NoStartupShortcut,
    [switch]$NoLaunch
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$InstallRoot = Join-Path $env:LOCALAPPDATA "sensed"
$BinDir = Join-Path $InstallRoot "bin"
$ConfigDir = Join-Path $env:APPDATA "sensed"
$ProfilesDir = Join-Path $ConfigDir "profiles"
$StartupShortcut = Join-Path ([Environment]::GetFolderPath("Startup")) "sensed-tray.lnk"

function Test-UsbipInstalled {
    if (Get-Command "usbip.exe" -ErrorAction SilentlyContinue) { return $true }
    $paths = @(
        "C:\Program Files\USBip\usbip.exe",
        "C:\Program Files\usbip-win2\usbip.exe",
        "C:\Program Files (x86)\USBip\usbip.exe"
    )
    return [bool]($paths | Where-Object { Test-Path $_ })
}

function Test-HidHideInstalled {
    $paths = @(
        "C:\Program Files\Nefarius Software Solutions\HidHide\x64\HidHideCLI.exe",
        "C:\Program Files\Nefarius Software Solutions\HidHide\HidHideCLI.exe"
    )
    return [bool]($paths | Where-Object { Test-Path $_ })
}

function Install-WithWingetOrGitHub {
    param(
        [string]$DisplayName,
        [string]$WingetId,
        [string]$GitHubRepo,
        [string]$AssetRegex,
        [string]$AllowedPrefix
    )

    Write-Host ""
    Write-Host "Installing $DisplayName..." -ForegroundColor Cyan

    if (Get-Command "winget.exe" -ErrorAction SilentlyContinue) {
        & winget.exe install --id $WingetId --exact --source winget --accept-source-agreements --accept-package-agreements
        if ($LASTEXITCODE -eq 0) {
            Write-Host "Installed $DisplayName via winget." -ForegroundColor Green
            return $true
        }
        Write-Warning "winget install returned exit code $LASTEXITCODE for $DisplayName; trying GitHub Releases fallback..."
    }

    try {
        $headers = @{ "User-Agent" = "sensed-installer" }
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$GitHubRepo/releases/latest" -Headers $headers
        $asset = $release.assets | Where-Object { $_.name -match $AssetRegex } | Select-Object -First 1
        if (-not $asset -or -not $asset.browser_download_url.StartsWith($AllowedPrefix)) {
            throw "Could not find a verified installer asset in $GitHubRepo."
        }
        $tmpFile = Join-Path $env:TEMP $asset.name
        Write-Host "Downloading $($asset.name)..."
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $tmpFile -UseBasicParsing
        Write-Host "Running installer for $DisplayName (accept the UAC prompt if shown)..."
        if ($tmpFile.EndsWith(".msi")) {
            $proc = Start-Process -FilePath "msiexec.exe" -ArgumentList "/i `"$tmpFile`" /passive /norestart" -Wait -PassThru
        } else {
            $proc = Start-Process -FilePath $tmpFile -ArgumentList "/passive /norestart" -Wait -PassThru
        }
        Remove-Item $tmpFile -Force -ErrorAction SilentlyContinue
        if ($proc.ExitCode -eq 0 -or $proc.ExitCode -eq 3010) {
            Write-Host "Installed $DisplayName." -ForegroundColor Green
            return $true
        }
        Write-Warning "$DisplayName installer exited with code $($proc.ExitCode)."
    } catch {
        Write-Warning "Automatic install of $DisplayName failed: $($_.Exception.Message)"
        Write-Host "Manual download: https://github.com/$GitHubRepo/releases/latest"
    }
    return $false
}

if ($Uninstall) {
    Get-Process sensed-tray, sensed -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    if (Test-Path $StartupShortcut) { Remove-Item $StartupShortcut -Force }
    if (Test-Path $BinDir) { Remove-Item $BinDir -Recurse -Force }
    Write-Host "Removed sensed binaries and startup shortcut. Config kept at $ConfigDir"
    Write-Host "To remove usbip-win2 or HidHide, uninstall them from Windows Settings -> Apps."
    exit 0
}

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RootDir = Split-Path -Parent $ScriptDir

$SourceBin = if (Test-Path (Join-Path $RootDir "bin\sensed.exe")) {
    Join-Path $RootDir "bin"
} elseif (Test-Path (Join-Path $RootDir "target\release\sensed.exe")) {
    Join-Path $RootDir "target\release"
} else {
    throw "Could not find sensed.exe. Extract the release zip and run install.cmd."
}

# Stop any older running instance so executables can be updated cleanly
Get-Process sensed-tray, sensed -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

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

$driverInstalledNow = $false
if (-not $SkipDrivers) {
    $usbipArch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "x64" }
    if (-not (Test-UsbipInstalled)) {
        $ok = Install-WithWingetOrGitHub `
            -DisplayName "usbip-win2 (signed virtual USB DualSense driver)" `
            -WingetId "vadimgrn.usbip-win2" `
            -GitHubRepo "vadimgrn/usbip-win2" `
            -AssetRegex "USBip.*$usbipArch\.(exe|msi)$" `
            -AllowedPrefix "https://github.com/vadimgrn/usbip-win2/"
        if ($ok) { $driverInstalledNow = $true }
    } else {
        Write-Host "usbip-win2 is already installed." -ForegroundColor Green
    }

    if (-not $SkipHidHide) {
        if (-not (Test-HidHideInstalled)) {
            $ok = Install-WithWingetOrGitHub `
                -DisplayName "HidHide (prevents double controller input)" `
                -WingetId "Nefarius.HidHide" `
                -GitHubRepo "nefarius/HidHide" `
                -AssetRegex "HidHide.*x64\.exe$" `
                -AllowedPrefix "https://github.com/nefarius/HidHide/"
            if ($ok) { $driverInstalledNow = $true }
        } else {
            Write-Host "HidHide is already installed." -ForegroundColor Green
        }
    }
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
Write-Host "Installed sensed to $BinDir" -ForegroundColor Green
Write-Host "Config directory: $ConfigDir"
if ($driverInstalledNow) {
    Write-Host ""
    Write-Host "A new driver was installed. Reboot your PC once if Windows asks, or if the virtual DualSense does not appear yet." -ForegroundColor Yellow
}

if (-not $NoLaunch) {
    Write-Host "Starting sensed-tray.exe..."
    Start-Process -FilePath (Join-Path $BinDir "sensed-tray.exe") -WorkingDirectory $BinDir
    Write-Host "Look for the sensed icon in your system tray (bottom-right), click it, and choose 'Start'." -ForegroundColor Green
}
