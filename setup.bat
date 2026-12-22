@echo off
REM DockLiner one-run setup for Windows Command Prompt. The work is done by setup.ps1.
set "PS1=%~dp0setup.ps1"
if exist "%PS1%" goto run
set "PS1=%TEMP%\dockliner_setup_%RANDOM%.ps1"
curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/setup.ps1 -o "%PS1%"
if errorlevel 1 (
    echo Could not download setup.ps1. Nothing was changed.
    exit /b 1
)
:run
powershell -NoProfile -ExecutionPolicy Bypass -File "%PS1%"
exit /b %ERRORLEVEL%
