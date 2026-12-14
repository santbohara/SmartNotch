@echo off
setlocal
rem pushd, unlike cd, also works for \\wsl.localhost and other network paths: it maps a drive letter.
pushd "%~dp0" || goto :fail

rem Cargo cannot reliably lock files on a network share, so from one, build on the local disk.
set "HERE=%~dp0"
if "%HERE:~0,2%"=="\\" set "CARGO_TARGET_DIR=%LOCALAPPDATA%\notch-island-target"
if not defined CARGO_TARGET_DIR set "CARGO_TARGET_DIR=target"

rem rustup does not always put cargo on the PATH.
where cargo >nul 2>nul || set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"

cargo build --release --target x86_64-pc-windows-msvc
if errorlevel 1 goto :fail

copy /y "%CARGO_TARGET_DIR%\x86_64-pc-windows-msvc\release\notch-island.exe" "notch-island.exe" >nul
if errorlevel 1 (
    echo Could not replace notch-island.exe. Quit the running app from its tray icon, then run this again.
    goto :fail
)
echo.
echo Done: notch-island.exe is in this folder.
popd
pause
exit /b 0

:fail
echo.
echo Build failed.
popd
pause
exit /b 1
