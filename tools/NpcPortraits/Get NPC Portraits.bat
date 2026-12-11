@echo off
setlocal
cd /d "%~dp0..\.."
call scripts\program.bat CRUCYSIAN_BUILDER crucysian-builder
if errorlevel 1 (echo The universe builder could not be prepared. See the message above. & pause & exit /b 1)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0Get-NpcPortraits.ps1" %*
if errorlevel 1 (echo Some portraits could not be fetched. See the receipt for details. & pause & exit /b 1)
echo NPC portraits are ready. Restart the server if it is already running.
pause
