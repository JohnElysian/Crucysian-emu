@echo off
setlocal
cd /d "%~dp0"
rem Setup runs from the unzipped folder; opened inside a zip, its other files are missing.
if not exist "%~dp0scripts\setup\Setup.ps1" (
  powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "Add-Type -AssemblyName PresentationFramework; [void][Windows.MessageBox]::Show('Please unzip Crucysian first. Right-click the zip file, choose Extract All, then open Setup.bat in the new folder.', 'Crucysian Setup')"
  exit /b 1
)
start "" /b powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -STA -File "%~dp0scripts\setup\Setup.ps1" %*
exit /b
