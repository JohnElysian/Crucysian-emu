@echo off
setlocal
cd /d "%~dp0"
call scripts\program.bat CRUCYSIAN_TOOLS crucysian-tools
if errorlevel 1 (echo The tools could not be prepared. See the message above. & pause & exit /b 1)
call scripts\program.bat CRUCYSIAN_BUILDER crucysian-builder
if errorlevel 1 (echo The tools could not be prepared. See the message above. & pause & exit /b 1)
:menu
cls
echo Crucysian tools
echo.
echo 1. Inspect client
echo 2. Validate settings
echo 3. Prepare NPC portraits
echo 4. Exit
choice /c 1234 /n /m "Choose 1-4: "
if errorlevel 4 exit /b 0
if errorlevel 3 goto portraits
if errorlevel 2 goto validate
if errorlevel 1 goto inspect
:inspect
"%CRUCYSIAN_BUILDER%" inspect
pause
goto menu
:validate
"%CRUCYSIAN_TOOLS%" validate
pause
goto menu
:portraits
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "tools\NpcPortraits\Get-NpcPortraits.ps1"
pause
goto menu
