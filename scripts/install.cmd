@echo off
title sensed Windows Installer
if exist "%~dp0scripts\install-windows.ps1" (
    powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\install-windows.ps1" %*
) else (
    powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install-windows.ps1" %*
)
echo.
pause
