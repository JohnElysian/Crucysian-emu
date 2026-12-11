@echo off
rem Client Logs: the live log viewer for every EVE client on this PC. A copy from the
rem public repo has it ready-made in bin; a copy built from source builds it once.
if not "%CRUCYSIAN_FROM_SOURCE%"=="1" if exist "%~dp0bin\ClientLogsViewer.exe" (
    start "" "%~dp0bin\ClientLogsViewer.exe"
    exit /b 0
)
if not exist "%~dp0tools\ClientLogs\target\release\ClientLogsListener.exe" (
    call "%~dp0tools\ClientLogs\build.bat"
    if errorlevel 1 (
        pause
        exit /b 1
    )
)
if not exist "%~dp0tools\ClientLogs\viewer\target\release\ClientLogsViewer.exe" (
    pushd "%~dp0tools\ClientLogs\viewer"
    cargo build --release --offline
    if errorlevel 1 (
        popd
        echo Client Logs could not be built. Please try again.
        pause
        exit /b 1
    )
    popd
)
start "" "%~dp0tools\ClientLogs\viewer\target\release\ClientLogsViewer.exe"
exit /b 0
