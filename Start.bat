@echo off
setlocal
cd /d "%~dp0"
echo Preparing Crucysian...
call scripts\program.bat CRUCYSIAN_BUILDER crucysian-builder
if errorlevel 1 (echo Preparation failed. See the message above. & pause & exit /b 1)
"%CRUCYSIAN_BUILDER%" universe --config config\default.toml >nul
if errorlevel 1 (echo Please open Setup.bat to set up your universe. & pause & exit /b 1)
call scripts\program.bat CRUCYSIAN_SERVER crucysian-server
if errorlevel 1 (echo Preparation failed. See the message above. & pause & exit /b 1)
call scripts\program.bat CRUCYSIAN_MARKET_SERVER crucysian-market-server
if errorlevel 1 (echo The market server could not be prepared. Open Setup.bat. & pause & exit /b 1)
"%CRUCYSIAN_SERVER%" --config config\default.toml --check
if errorlevel 1 (echo Crucysian could not start. See the message above. & pause & exit /b 1)
rem Problems met while running are kept in runtime\logs\server.log, under 10 MB.
if not exist runtime\logs mkdir runtime\logs
if exist runtime\logs\server.log for %%F in (runtime\logs\server.log) do if %%~zF GTR 10485760 move /y runtime\logs\server.log runtime\logs\server.old.log >nul
if exist config\pilots.json call :pilots
echo Starting Crucysian...
"%CRUCYSIAN_SERVER%" --config config\default.toml 2>> runtime\logs\server.log
if errorlevel 1 (echo. & echo Crucysian stopped because of a problem. The end of runtime\logs\server.log: & powershell -NoProfile -Command "Get-Content -LiteralPath 'runtime\logs\server.log' -Tail 12")
pause
exit /b

:pilots
rem The owner tool enrols accounts with the single writer before the server
rem opens the universe. An unavailable companion never prevents human play.
call scripts\program.bat CRUCYSIAN_PILOTS crucysian-pilots find
if errorlevel 1 goto pilots_issue
if exist runtime\logs\pilots.log for %%F in (runtime\logs\pilots.log) do if %%~zF GTR 10485760 move /y runtime\logs\pilots.log runtime\logs\pilots.old.log >nul
"%CRUCYSIAN_PILOTS%" prepare 2>> runtime\logs\pilots.log
if errorlevel 1 goto pilots_issue
start "" /b "%CRUCYSIAN_PILOTS%" run <nul >> runtime\logs\pilots.log 2>&1
exit /b 0

:pilots_issue
echo Player Bots could not start. Check Setup.bat and runtime\logs\pilots.log. Your server will still start.
exit /b 0
