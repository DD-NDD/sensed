# sensed Windows installer (double-click install.cmd or run in PowerShell)
param(
    [switch]$Uninstall,
    [switch]$SkipDrivers,
    [switch]$SkipHidHide,
    [switch]$SkipHidHideConfig,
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
$HidHideCliCandidates = @(
    "C:\Program Files\Nefarius Software Solutions\HidHide\x64\HidHideCLI.exe",
    "C:\Program Files\Nefarius Software Solutions\HidHide\HidHideCLI.exe"
)

function Get-HidHideCliPath {
    return ($HidHideCliCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1)
}

function Test-UsbipInstalled {
    if (Get-Command "usbip.exe" -ErrorAction SilentlyContinue) { return $true }
    $paths = @(
        "C:\Program Files\USBip\usbip.exe",
        "C:\Program Files\usbip-win2\usbip.exe",
        "C:\Program Files (x86)\USBip\usbip.exe"
    )
    return [bool]($paths | Where-Object { Test-Path $_ })
}

function Test-IsAdmin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($id)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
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

function Configure-HidHideRules {
    param(
        [string]$CliPath,
        [string]$SensedExePath
    )

    Write-Host ""
    Write-Host "Configuring HidHide automatically..." -ForegroundColor Cyan

    # Whitelist sensed.exe so it can still read the physical APEX 6 while games cannot.
    & $CliPath --app-reg "$SensedExePath" | Out-Null

    $raw = (& $CliPath --dev-gaming 2>$null) -join "`n"
    $hidPhysical = 0
    $unhidVirtual = 0
    if ($raw) {
        try {
            $parsed = $raw | ConvertFrom-Json
            foreach ($entry in $parsed) {
                $devices = if ($entry.devices) { $entry.devices } else { @($entry) }
                foreach ($dev in $devices) {
                    $inst = [string]$dev.deviceInstancePath
                    $name = [string]$dev.friendlyName
                    if (-not $inst) { continue }
                    if ($inst -match "VID_37D7&PID_2502" -or $name -match "Flydigi APEX 6") {
                        & $CliPath --dev-hide "$inst" | Out-Null
                        Write-Host "  Hidden physical pad: $name ($inst)" -ForegroundColor Green
                        $hidPhysical++
                    } elseif ($inst -match "VID_054C&PID_0CE6" -or $name -match "DualSense") {
                        & $CliPath --dev-unhide "$inst" | Out-Null
                        Write-Host "  Ensured virtual DualSense stays visible: $name" -ForegroundColor Green
                        $unhidVirtual++
                    }
                }
            }
        } catch {
            Write-Warning "Could not parse HidHideCLI device list JSON: $($_.Exception.Message)"
        }
    }

    & $CliPath --cloak-on | Out-Null
    Write-Host "  Whitelisted: $SensedExePath" -ForegroundColor Green
    Write-Host "  Enabled HidHide device hiding (--cloak-on)." -ForegroundColor Green
    if ($hidPhysical -eq 0) {
        Write-Warning "No Flydigi APEX 6 detected during HidHide setup. Connect it, then re-run install.cmd (or hide only Flydigi APEX 6 in HidHide)."
    }
    if ($unhidVirtual -gt 0 -or $hidPhysical -gt 0) {
        Write-Host "  Unplug/replug (or power-cycle) your controller once so HidHide rules take effect." -ForegroundColor Yellow
    }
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
        if (-not (Get-HidHideCliPath)) {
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

$hidHideCli = Get-HidHideCliPath
$sensedExe = Join-Path $BinDir "sensed.exe"
if (-not $SkipHidHide -and -not $SkipHidHideConfig -and $hidHideCli) {
    if (Test-IsAdmin) {
        Configure-HidHideRules -CliPath $hidHideCli -SensedExePath $sensedExe
    } else {
        Write-Host ""
        Write-Host "Requesting administrator permission to configure HidHide automatically..." -ForegroundColor Cyan
        $helperLines = @(
            "`$cli = '$($hidHideCli.Replace("'", "''"))'",
            "`$exe = '$($sensedExe.Replace("'", "''"))'",
            "& `$cli --app-reg `"`$exe`" | Out-Null",
            "`$raw = (& `$cli --dev-gaming 2>`$null) -join `"``n`"",
            "if (`$raw) {",
            "  try {",
            "    foreach (`$entry in (`$raw | ConvertFrom-Json)) {",
            "      `$devs = if (`$entry.devices) { `$entry.devices } else { @(`$entry) }",
            "      foreach (`$d in `$devs) {",
            "        `$inst = [string]`$d.deviceInstancePath",
            "        `$name = [string]`$d.friendlyName",
            "        if (-not `$inst) { continue }",
            "        if (`$inst -match 'VID_37D7&PID_2502' -or `$name -match 'Flydigi APEX 6') {",
            "          & `$cli --dev-hide `"`$inst`" | Out-Null",
            "        } elseif (`$inst -match 'VID_054C&PID_0CE6' -or `$name -match 'DualSense') {",
            "          & `$cli --dev-unhide `"`$inst`" | Out-Null",
            "        }",
            "      }",
            "    }",
            "  } catch {}",
            "}",
            "& `$cli --cloak-on | Out-Null"
        )
        $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes(($helperLines -join "`n")))
        try {
            $proc = Start-Process -FilePath "powershell.exe" -Verb RunAs -ArgumentList "-NoProfile -EncodedCommand $encoded" -Wait -PassThru
            if ($proc.ExitCode -eq 0) {
                Write-Host "Configured HidHide automatically (whitelisted sensed.exe, hid APEX 6, kept DualSense visible, enabled hiding)." -ForegroundColor Green
                Write-Host "Unplug/replug (or power-cycle) your controller once so HidHide rules take effect." -ForegroundColor Yellow
            } else {
                Write-Warning "Elevated HidHide configuration exited with code $($proc.ExitCode)."
            }
        } catch {
            Write-Warning "Skipped HidHide auto-configuration (UAC cancelled or failed): $($_.Exception.Message)"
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
Write-Host "Tip: For games with controller-speaker routing (phone/GPS/radio), set Controller speaker to 'Main output' in game settings."

if (-not $NoLaunch) {
    Write-Host "Starting sensed-tray.exe..."
    Start-Process -FilePath (Join-Path $BinDir "sensed-tray.exe") -WorkingDirectory $BinDir
    Write-Host "Look for the sensed icon in your system tray (bottom-right), click it, and choose 'Start'." -ForegroundColor Green
}
