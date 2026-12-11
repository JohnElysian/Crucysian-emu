@echo off
rem Sets the variable named %1 to the Crucysian program %2 (its package name, such as
rem crucysian-server). A copy that holds the universe builder's source builds every
rem program from source, and so does any copy when CRUCYSIAN_FROM_SOURCE=1, except
rem the universe builder and the LAN client, whose source is not public. Otherwise the
rem program is the ready-made one in bin. With "find" as %3 it only looks and builds
rem nothing.
rem No setlocal, so the caller keeps the variable.
set "CRUCYSIAN_PROGRAM=%~dp0..\bin\%~2.exe"
set "CRUCYSIAN_PROGRAM_BUILD="
if exist "%~dp0..\crates\builder\Cargo.toml" set "CRUCYSIAN_PROGRAM_BUILD=1"
if "%CRUCYSIAN_FROM_SOURCE%"=="1" if /i not "%~2"=="crucysian-builder" if /i not "%~2"=="crucysian-client" set "CRUCYSIAN_PROGRAM_BUILD=1"
if "%CRUCYSIAN_PROGRAM_BUILD%"=="1" set "CRUCYSIAN_PROGRAM=%~dp0..\target\release\%~2.exe"
if "%CRUCYSIAN_PROGRAM_BUILD%"=="1" if /i not "%~3"=="find" (
    call "%~dp0build.bat" %~2
    if errorlevel 1 exit /b 1
)
if not exist "%CRUCYSIAN_PROGRAM%" (
    echo %~2.exe is missing. Open Setup.bat.
    exit /b 1
)
set "%~1=%CRUCYSIAN_PROGRAM%"
exit /b 0
