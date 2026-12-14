@echo off
rem Run this INSIDE a Remote Desktop session before you leave it.
rem It hands your Windows session back to the PC's own screen, unlocked, so the game renders on the
rem graphics card and the stream can use fast capture. Your Remote Desktop window disconnects: that is expected.
rem Needs administrator rights (Windows will ask).
if /i "%SESSIONNAME%"=="Console" (
  echo This session is already on the PC's own screen. Nothing to do.
  pause
  exit /b 0
)
powershell -NoProfile -Command "Start-Process tscon -ArgumentList '%SESSIONNAME%','/dest:console' -Verb RunAs"
