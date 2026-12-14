@echo off
rem One-time setup: lets the UDP fast path through Windows Firewall, from Tailscale devices only.
net session >nul 2>&1 || (powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs" & exit /b)
powershell -NoProfile -Command "Remove-NetFirewallRule -DisplayName 'PlayFromOutside UDP' -ErrorAction SilentlyContinue; New-NetFirewallRule -DisplayName 'PlayFromOutside UDP' -Direction Inbound -Protocol UDP -LocalPort 8443 -RemoteAddress 100.64.0.0/10 -Action Allow | Out-Null; Write-Host 'Done: UDP port 8443 is open to your Tailscale devices.'"
pause
