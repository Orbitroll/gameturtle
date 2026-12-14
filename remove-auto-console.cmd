@echo off
rem Removes the automatic "session to screen" task.
net session >nul 2>&1 || (powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs" & exit /b)
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0auto-console.ps1" -Remove
pause
