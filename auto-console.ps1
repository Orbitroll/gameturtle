# Installs (or with -Remove, removes) a Windows task that puts your session back on the PC's own screen
# every time a Remote Desktop connection ends, so games keep drawing and can be streamed.
# Needs administrator rights once. The task runs one fixed built-in command; it does not run any file from this folder.
param([switch]$Remove)
$name = 'PlayFromOutside - session to screen'

if ($Remove) {
    Unregister-ScheduledTask -TaskName $name -Confirm:$false -ErrorAction SilentlyContinue
    Write-Host 'Removed.'
    return
}

$xml = @'
<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>PlayFromOutside: when Remote Desktop disconnects, attach the signed-in session to the PC's screen so games can be streamed.</Description>
  </RegistrationInfo>
  <Triggers>
    <SessionStateChangeTrigger>
      <Enabled>true</Enabled>
      <StateChange>RemoteDisconnect</StateChange>
    </SessionStateChangeTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT1M</ExecutionTimeLimit>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe</Command>
      <Arguments>-NoProfile -WindowStyle Hidden -Command "Start-Sleep 2; $s = (Get-Process explorer -ErrorAction SilentlyContinue | Select-Object -First 1).SessionId; if ($s) { C:\Windows\System32\tscon.exe $s /dest:console }"</Arguments>
    </Exec>
  </Actions>
</Task>
'@

Register-ScheduledTask -TaskName $name -Xml $xml -Force | Out-Null
Write-Host 'Installed. From now on, just close Remote Desktop: the session moves to the PC screen by itself.'
Write-Host 'To undo: remove-auto-console.cmd'
