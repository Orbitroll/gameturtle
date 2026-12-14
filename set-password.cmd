@echo off
rem Sets the sign-in password (at least 12 characters). Restart start.cmd afterwards.
"%~dp0dist\pfo-host.exe" set-password
pause
