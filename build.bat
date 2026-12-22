@echo off
rem One exe for Windows 7, 10 and 11. The win7 target rebuilds the standard library from source,
rem which stable Rust only accepts with RUSTC_BOOTSTRAP.
cd /d "%~dp0"
set RUSTC_BOOTSTRAP=1
rem Keep the builder's user name out of the exe (this replaces the flags of .cargo\config.toml).
set RUSTFLAGS=-C target-feature=+crt-static --remap-path-prefix=%USERPROFILE%=~
cargo build --release -Zbuild-std=std,panic_abort --target x86_64-win7-windows-msvc --target-dir target/w7 || exit /b 1
if not exist dist mkdir dist
rem The exe may be running: it can be renamed, not overwritten.
if exist dist\pclink.exe (
  del /q dist\pclink.old.exe >nul 2>&1
  ren dist\pclink.exe pclink.old.exe
)
copy /y target\w7\x86_64-win7-windows-msvc\release\pclink.exe dist\pclink.exe >nul || exit /b 1
echo dist\pclink.exe
