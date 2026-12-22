@echo off
rem PC-Link: build once if needed, then open the panel.
cd /d "%~dp0"
if not exist dist\pclink.exe call build.bat || exit /b 1
dist\pclink.exe %*
