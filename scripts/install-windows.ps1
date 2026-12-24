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
            $proc = Start-Process -FilePath $tmpFile -ArgumentList "/SILENT /SUPPRESSMSGBOXES /NORESTART" -Wait -PassThru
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

function Stop-SensedProcesses {
    param([string]$SensedExePath)

    if ($SensedExePath -and (Test-Path $SensedExePath)) {
        try {
            & $SensedExePath stop 2>$null | Out-Null
            for ($i = 0; $i -lt 20; $i++) {
                if (-not (Get-Process sensed -ErrorAction SilentlyContinue)) { break }
                Start-Sleep -Milliseconds 150
            }
        } catch {}
    }
    Get-Process sensed-tray, sensed -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 250
}

function Invoke-HidHideCli {
    param(
        [string]$CliPath,
        [string[]]$ArgsList
    )
    & $CliPath @ArgsList | Out-Null
    return $LASTEXITCODE
}

function Get-HidHideActionScript {
    param(
        [string]$Mode,
        [string]$CliPath,
        [string]$SensedExePath
    )
    $escCli = $CliPath.Replace("'", "''")
    $escExe = $SensedExePath.Replace("'", "''")
    if ($Mode -eq "uninstall") {
        return @"
`$ErrorActionPreference = 'Stop'
`$cli = '$escCli'
`$exe = '$escExe'
`$rc = 0
& `$cli --app-unreg "`$exe" | Out-Null
if (`$LASTEXITCODE -ne 0) { `$rc = `$LASTEXITCODE }
`$raw = (& `$cli --dev-gaming 2>`$null) -join "``n"
if (`$raw) {
  try {
    foreach (`$entry in (`$raw | ConvertFrom-Json)) {
      `$entryName = [string]`$entry.friendlyName
      `$devs = if (`$entry.devices) { `$entry.devices } else { @(`$entry) }
      foreach (`$d in `$devs) {
        `$name = if (`$d.friendlyName) { [string]`$d.friendlyName } else { `$entryName }
        `$paths = @()
        if (`$d.deviceInstancePath) { `$paths += [string]`$d.deviceInstancePath }
        if (`$d.baseContainerDeviceInstancePath) { `$paths += [string]`$d.baseContainerDeviceInstancePath }
        `$paths = `$paths | Select-Object -Unique
        `$isApex = (`$name -match 'Flydigi APEX 6') -or (`$paths | Where-Object { `$_ -match 'VID_37D7&PID_2502' })
        if (`$isApex) {
          foreach (`$p in `$paths) {
            & `$cli --dev-unhide "`$p" | Out-Null
            if (`$LASTEXITCODE -ne 0) { `$rc = `$LASTEXITCODE }
          }
        }
      }
    }
  } catch { `$rc = 1 }
}
& `$cli --cloak-off | Out-Null
if (`$LASTEXITCODE -ne 0) { `$rc = `$LASTEXITCODE }
exit `$rc
"@
    }
    return @"
`$ErrorActionPreference = 'Stop'
`$cli = '$escCli'
`$exe = '$escExe'
`$rc = 0
& `$cli --app-reg "`$exe" | Out-Null
if (`$LASTEXITCODE -ne 0) { `$rc = `$LASTEXITCODE }
`$raw = (& `$cli --dev-gaming 2>`$null) -join "``n"
`$hidCount = 0
if (`$raw) {
  try {
    foreach (`$entry in (`$raw | ConvertFrom-Json)) {
      `$entryName = [string]`$entry.friendlyName
      `$devs = if (`$entry.devices) { `$entry.devices } else { @(`$entry) }
      foreach (`$d in `$devs) {
        `$name = if (`$d.friendlyName) { [string]`$d.friendlyName } else { `$entryName }
        `$paths = @()
        if (`$d.deviceInstancePath) { `$paths += [string]`$d.deviceInstancePath }
        if (`$d.baseContainerDeviceInstancePath) { `$paths += [string]`$d.baseContainerDeviceInstancePath }
        `$paths = `$paths | Select-Object -Unique
        `$isApex = (`$name -match 'Flydigi APEX 6') -or (`$paths | Where-Object { `$_ -match 'VID_37D7&PID_2502' })
        `$isDualSense = (`$name -match 'DualSense') -or (`$paths | Where-Object { `$_ -match 'VID_054C&PID_0CE6' })
        if (`$isApex -and -not `$isDualSense) {
          foreach (`$p in `$paths) {
            if (`$p -match 'VID_054C') { continue }
            & `$cli --dev-hide "`$p" | Out-Null
            if (`$LASTEXITCODE -ne 0) { `$rc = `$LASTEXITCODE } else { `$hidCount++ }
          }
        } elseif (`$isDualSense) {
          foreach (`$p in `$paths) {
            & `$cli --dev-unhide "`$p" | Out-Null
            if (`$LASTEXITCODE -ne 0) { `$rc = `$LASTEXITCODE }
          }
        }
      }
    }
  } catch { `$rc = 1 }
}
& `$cli --cloak-on | Out-Null
if (`$LASTEXITCODE -ne 0) { `$rc = `$LASTEXITCODE }
if (`$rc -eq 0 -and `$hidCount -eq 0) { exit 2 }
exit `$rc
"@
}

function Invoke-HidHideSetup {
    param(
        [string]$Mode,
        [string]$CliPath,
        [string]$SensedExePath
    )

    if (-not $CliPath) { return }
    $label = if ($Mode -eq "uninstall") { "Removing HidHide rules" } else { "Configuring HidHide automatically" }
    Write-Host ""
    Write-Host "$label..." -ForegroundColor Cyan

    if (Test-IsAdmin) {
        $scriptText = Get-HidHideActionScript -Mode $Mode -CliPath $CliPath -SensedExePath $SensedExePath
        & ([scriptblock]::Create($scriptText))
        $exitCode = $LASTEXITCODE
    } else {
        Write-Host "Requesting administrator permission for HidHide..." -ForegroundColor Cyan
        $scriptText = Get-HidHideActionScript -Mode $Mode -CliPath $CliPath -SensedExePath $SensedExePath
        $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($scriptText))
        try {
            $proc = Start-Process -FilePath "powershell.exe" -Verb RunAs -ArgumentList "-NoProfile -EncodedCommand $encoded" -Wait -PassThru
            $exitCode = $proc.ExitCode
        } catch {
            Write-Warning "Skipped HidHide step (UAC cancelled or failed): $($_.Exception.Message)"
            return
        }
    }

    if ($Mode -eq "uninstall") {
        if ($exitCode -eq 0) {
            Write-Host "Cleaned up HidHide rules (unregistered sensed.exe, unhid APEX 6, disabled hiding)." -ForegroundColor Green
        } else {
            Write-Warning "HidHide cleanup returned exit code $exitCode. Check HidHide if your controller stays hidden."
        }
    } else {
        if ($exitCode -eq 0) {
            Write-Host "Configured HidHide automatically (whitelisted sensed.exe, hid APEX 6, kept DualSense visible, enabled hiding)." -ForegroundColor Green
            Write-Host "Unplug/replug (or power-cycle) your controller once so HidHide rules take effect." -ForegroundColor Yellow
        } elseif ($exitCode -eq 2) {
            Write-Warning "HidHide enabled, but no Flydigi APEX 6 was connected during setup. Plug it in and re-run install.cmd."
        } else {
            Write-Warning "HidHide auto-configuration returned exit code $exitCode."
        }
    }
}

$sensedExe = Join-Path $BinDir "sensed.exe"

if ($Uninstall) {
    Stop-SensedProcesses -SensedExePath $sensedExe
    $hidHideCli = Get-HidHideCliPath
    if ($hidHideCli -and -not $SkipHidHideConfig) {
        Invoke-HidHideSetup -Mode "uninstall" -CliPath $hidHideCli -SensedExePath $sensedExe
    }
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

# Stop any older running instance gracefully so executables can be updated cleanly
Stop-SensedProcesses -SensedExePath $sensedExe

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
if (-not $SkipHidHide -and -not $SkipHidHideConfig -and $hidHideCli) {
    Invoke-HidHideSetup -Mode "configure" -CliPath $hidHideCli -SensedExePath $sensedExe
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
    Write-Host "Starting sensed-tray.exe (daemon starts automatically in the background)..."
    Start-Process -FilePath (Join-Path $BinDir "sensed-tray.exe") -WorkingDirectory $BinDir
    Write-Host "Done! The sensed icon in your system tray (bottom-right) shows live controller status and profiles." -ForegroundColor Green
}
