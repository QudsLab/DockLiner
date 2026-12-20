@echo off
REM DockLiner in-place upgrade for Windows (keeps .env, database, projects, downloads).
REM Usage: upgrade.bat            (upgrade %ProgramData%\DockLiner)
REM        upgrade.bat -Check     (only show what would change)
REM        upgrade.bat -Dir D:\DockLiner
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0upgrade.ps1" %*
exit /b %ERRORLEVEL%
