@echo off
setlocal
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0bootstrap.ps1"
if errorlevel 1 exit /b 1
if exist "%~dp0..\_local\toolchain\cargo\bin\cargo.exe" (
  set "CARGO_HOME=%~dp0..\_local\toolchain\cargo"
  set "RUSTUP_HOME=%~dp0..\_local\toolchain\rustup"
  set "PATH=%~dp0..\_local\toolchain\cargo\bin;%PATH%"
)
if exist "%~dp0..\_local\toolchain\gcc\.ready" if exist "%~dp0..\_local\toolchain\gcc\mingw64\bin\gcc.exe" set "PATH=%~dp0..\_local\toolchain\gcc\mingw64\bin;%PATH%"
rem --locked: build exactly the reviewed Cargo.lock, never a newly resolved one.
cargo +1.100.1-x86_64-pc-windows-gnu build --release --locked -p %~1
exit /b %errorlevel%
