<#
.SYNOPSIS
  One-time setup: starts ggoled at logon, as administrator, without a UAC prompt.

.DESCRIPTION
  Creates a Task Scheduler task that runs ggoled_app.exe when you log on, with
  highest privileges. Admin rights are needed for PC lighting control (the ASUS
  Aura SDK and managing Armoury Crate's LightingService).

  Run from an elevated (Administrator) PowerShell:
    .\Install-GgoledAutostart.ps1 -ExePath "C:\Tools\ggoled\ggoled_app.exe"   (or just the folder)

  Re-run it if you move the exe. Start it now without logging off:
    schtasks /run /tn "ggoled"
  Remove with:
    Unregister-ScheduledTask -TaskName "ggoled"
#>
#Requires -RunAsAdministrator
param(
    [Parameter(Mandatory = $true)][string]$ExePath,
    [string]$TaskName = "ggoled"
)

# Accept the folder too
if (Test-Path $ExePath -PathType Container) { $ExePath = Join-Path $ExePath "ggoled_app.exe" }
if (-not (Test-Path $ExePath -PathType Leaf)) { throw "$ExePath not found (give the path to ggoled_app.exe, or its folder)." }
$ExePath = (Resolve-Path $ExePath).Path

$action = New-ScheduledTaskAction -Execute $ExePath -WorkingDirectory (Split-Path $ExePath)
$trigger = New-ScheduledTaskTrigger -AtLogOn -User "$env:USERDOMAIN\$env:USERNAME"
$principal = New-ScheduledTaskPrincipal -UserId "$env:USERDOMAIN\$env:USERNAME" -LogonType Interactive -RunLevel Highest
# No time limit (it runs all session); don't start a second copy
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew

Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Principal $principal `
    -Settings $settings -Force | Out-Null
Write-Host "Registered task '$TaskName': starts $ExePath at logon, as administrator."
Write-Host "Start it now:  schtasks /run /tn `"$TaskName`""
