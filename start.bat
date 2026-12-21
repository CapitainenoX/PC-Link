@echo off
rem PC-Link: build if needed, then open the menu (share / connect).
cd /d "%~dp0"
if not exist target\release\pclink.exe (
  echo Compilation de PC-Link...
  cargo build --release || exit /b 1
)
target\release\pclink.exe %*
