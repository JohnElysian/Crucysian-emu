@echo off
setlocal
cd /d "%~dp0"
if not exist "tools\PlayerBots\PlayerBots.ps1" (
    echo Extract the whole Crucysian folder before opening PlayerBots.
    pause
    exit /b 1
)
start "" /b powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -STA -File "%~dp0tools\PlayerBots\PlayerBots.ps1"
exit /b
