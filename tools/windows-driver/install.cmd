@echo off
rem Installs the 3D graphics driver of this disc. Double-click it; run it again to update.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1" %*
