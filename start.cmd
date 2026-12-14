@echo off
rem Starts the streaming server. Leave this window open while you play.
"%~dp0dist\pfo-host.exe" %*
if errorlevel 1 pause
