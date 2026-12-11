@echo off
setlocal
cd /d "%~dp0"
cargo build --release --locked --bin ClientLogsListener --bin ClientLogsFollow
exit /b %errorlevel%
