# Starts or stops moving text on nuck10's screen, in test's session, so there is a picture to
# measure: Scroll = a console window of ordinary size with a line every 30 ms (plan 5's "text
# scrolling in a console window"); Full = a maximised console flooded with random text (plan 5's
# "a full screen of moving text", about 64 KB a frame); Stop = ends it.
#
# Changes on nuck10:
#   - C:\rmstsc\handcheck\motion.ps1 (the text writer) and the scheduled task
#     rmstsc-handcheck-motion (runs it as test, only while test is logged on);
#   - a console window in test's session.
# Undo: .\motion.ps1 -Kind Stop (ends only the writer this script started, by its command line;
# removes the task and the file). No key is sent anywhere.
#
# With the service, test may have more than one session; Windows starts the task in the session
# it picks. If the client's picture stays still, start motion by hand there.
#
#   .\motion.ps1 -Kind Full | Scroll | Stop

param([Parameter(Mandatory)][ValidateSet('Scroll', 'Full', 'Stop')][string]$Kind)
. (Join-Path $PSScriptRoot 'common.ps1')

$task = 'rmstsc-handcheck-motion'
$stopIt = @"
Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" | Where-Object { `$_.CommandLine -like '*rmstsc\handcheck\motion.ps1*' } | ForEach-Object { Invoke-CimMethod -InputObject `$_ -MethodName Terminate | Out-Null; 'ended the writer, process ' + `$_.ProcessId }
Unregister-ScheduledTask -TaskName '$task' -Confirm:`$false -ErrorAction SilentlyContinue
"@

if ($Kind -eq 'Stop') {
    Invoke-Nuck10 @"
$stopIt
Remove-Item -LiteralPath C:\rmstsc\handcheck\motion.ps1 -ErrorAction SilentlyContinue
'motion stopped'
"@
    return
}

# The writer, as it runs on nuck10 (ASCII only).
$writer = if ($Kind -eq 'Full') {
    @'
$Host.UI.RawUI.WindowTitle = 'rmstsc motion (full)'
$chars = [char[]](33..126)
$random = New-Object System.Random 7
$text = -join (1..20000 | ForEach-Object { $chars[$random.Next($chars.Length)] })
$k = 0
while ($true) {
    $w = [Math]::Max(20, [Console]::WindowWidth - 1)
    $k = ($k + 131) % (20000 - $w)
    [Console]::Out.WriteLine($text.Substring($k, $w))
}
'@
} else {
    @'
$Host.UI.RawUI.WindowTitle = 'rmstsc motion (scroll)'
$i = 0
while ($true) {
    $i++
    [Console]::Out.WriteLine(('{0,8}  The quick brown fox jumps over the lazy dog. 0123456789' -f $i))
    Start-Sleep -Milliseconds 30
}
'@
}
$max = if ($Kind -eq 'Full') { '/max ' } else { '' }
$argument = ConvertTo-PsLiteral "/c start `"rmstsc motion`" $max powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\rmstsc\handcheck\motion.ps1"
$encodedWriter = [Convert]::ToBase64String([Text.Encoding]::ASCII.GetBytes($writer))

Invoke-Nuck10 @"
$stopIt
New-Item -ItemType Directory -Force -Path C:\rmstsc\handcheck | Out-Null
[System.IO.File]::WriteAllBytes('C:\rmstsc\handcheck\motion.ps1', [Convert]::FromBase64String('$encodedWriter'))
`$action = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument $argument
`$principal = New-ScheduledTaskPrincipal -UserId '$TestUser' -LogonType Interactive
Register-ScheduledTask -TaskName '$task' -Action `$action -Principal `$principal -Force | Out-Null
Start-ScheduledTask -TaskName '$task'
Start-Sleep -Seconds 3
`$running = @(Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" | Where-Object { `$_.CommandLine -like '*rmstsc\handcheck\motion.ps1*' })
if (`$running.Count -gt 0) { 'motion ($Kind) running in session ' + `$running[0].SessionId } else { 'warning: the writer did not start (is test logged on?)' }
"@
