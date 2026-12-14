@echo off
rem Gets (or re-gets) a Let's Encrypt certificate. First run asks for the name, the agreement and a Cloudflare token.
"%~dp0dist\pfo-host.exe" get-cert %*
pause
