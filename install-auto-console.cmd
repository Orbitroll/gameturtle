@echo off
rem One-time setup: after this, closing Remote Desktop automatically puts your session back on the PC's screen.
net session >nul 2>&1 || (powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs" & exit /b)
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0auto-console.ps1"
pause
