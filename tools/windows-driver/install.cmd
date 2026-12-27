@echo off
rem Installs the 3D graphics driver of this disc. Double-click it; run it again to update.
set here=%~dp0
ver | find " 6.1." >nul && set here=%~dp0windows7\
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%here%install.ps1" %*
