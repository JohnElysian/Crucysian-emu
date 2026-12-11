@echo off
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%~dp0ReadLive.ps1" %*
exit /b %errorlevel%
