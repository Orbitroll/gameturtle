@echo off
rem Rebuilds the program into dist\ (stop start.cmd first). Your password and settings in dist\data are kept.
cd /d "%~dp0server"
cargo build --release || exit /b 1
copy /y target\release\pfo-host.exe ..\dist\pfo-host.exe >nul || exit /b 1
echo Build finished.
