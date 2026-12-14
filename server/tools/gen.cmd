@echo off
setlocal
for /f "usebackq tokens=*" %%i in (`"%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -property installationPath`) do set VS=%%i
call "%VS%\VC\Auxiliary\Build\vcvars64.bat" >nul
cd /d "%~dp0"
cl /nologo /EHsc /W3 /Fo:nvlayout.obj /Fe:nvlayout.exe nvlayout.cpp || exit /b 1
.\nvlayout.exe > ..\src\nvenc_layout.rs
del nvlayout.obj nvlayout.exe
