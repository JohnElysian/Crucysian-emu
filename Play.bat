@echo off
setlocal
cd /d "%~dp0"
call scripts\program.bat CRUCYSIAN_BUILDER crucysian-builder find >nul
if errorlevel 1 (
    echo Open Setup.bat first to choose and prepare your client.
    pause
    exit /b 1
)
"%CRUCYSIAN_BUILDER%" launch-client
if errorlevel 1 (
    pause
    exit /b 1
)
exit /b 0
