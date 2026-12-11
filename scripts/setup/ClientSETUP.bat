@echo off
setlocal
rem The whole folder is needed; opened inside a zip, or copied alone, its other files are missing.
if not exist "%~dp0Crucysian\setup\ClientSetup.ps1" (
  powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "Add-Type -AssemblyName PresentationFramework; [void][Windows.MessageBox]::Show('Please copy the whole ClientSETUP folder to this PC first. If it is in a zip file, right-click it and choose Extract All.', 'Crucysian')"
  exit /b 1
)
start "" /b powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -STA -File "%~dp0Crucysian\setup\ClientSetup.ps1" %*
exit /b
