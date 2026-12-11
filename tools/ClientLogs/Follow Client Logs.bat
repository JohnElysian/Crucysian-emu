@echo off
if not "%~1"=="" goto stream
if not exist "%~dp0..\..\Client Logs.bat" goto missing_viewer
call "%~dp0..\..\Client Logs.bat"
exit /b %errorlevel%

:missing_viewer
echo Client Logs could not open because its launcher is missing.
echo Please restore the project files and try again.
pause >nul
exit /b 1

:stream
rem The follower built from source, otherwise the ready-made one in bin.
setlocal
set "FOLLOW=%~dp0target\release\ClientLogsFollow.exe"
if not exist "%FOLLOW%" set "FOLLOW=%~dp0..\..\bin\ClientLogsFollow.exe"
if not exist "%FOLLOW%" (
  >&2 echo Build Client Logs first using build.bat.
  exit /b 1
)
"%FOLLOW%" %*
exit /b %errorlevel%
