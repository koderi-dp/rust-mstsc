# Uninstalls the service from nuck10 and checks the machine against the snapshot taken by
# service-install.ps1.
#
# Steps: stops the service; runs
#   rmstsc-server uninstall --firewall --remove-data --restart-termservice
# removes C:\Program Files\rmstsc-server; moves test's console session (the id service-install.ps1
# kept) back to the console with tscon, through a one-shot SYSTEM task
# (rmstsc-handcheck-tscon, deleted right after); starts plan 5's standalone server again (unless
# -NoStandalone); takes snapshot after-service-<time> and compares it with the one before.
#
# Changes on nuck10: removes everything the install added (the uninstall's own list), the
# program's folder, TermService restarted (ends every Remote Desktop session there); test's
# session moved to the console; the standalone server started. Undo: .\service-install.ps1.
#
#   .\service-uninstall.ps1 [-NoStandalone]

param([switch]$NoStandalone)
. (Join-Path $PSScriptRoot 'common.ps1')

Invoke-Nuck10 @'
$exe = 'C:\Program Files\rmstsc-server\rmstsc-server.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw "$exe is missing: nothing to uninstall with" }
if (Get-Service -Name rmstsc-server -ErrorAction SilentlyContinue) { Stop-Service -Name rmstsc-server -Force }
& $exe uninstall --firewall --remove-data --restart-termservice
$code = $LASTEXITCODE
Start-Sleep -Seconds 2
Remove-Item -LiteralPath 'C:\Program Files\rmstsc-server' -Recurse -Force -ErrorAction SilentlyContinue
if (Test-Path -LiteralPath 'C:\Program Files\rmstsc-server') { 'warning: C:\Program Files\rmstsc-server could not be removed' }
if ($code -ne 0) { throw "uninstall exit code $code (see its lines above); run it again after fixing what it names" }
'uninstalled'
'@

$idFile = Join-Path $RepoRoot 'target\nuck10-snapshots\console-session.txt'
$consoleId = if (Test-Path -LiteralPath $idFile) { (Get-Content -LiteralPath $idFile -Raw).Trim() } else { 'none' }
if ($consoleId -match '^\d+$') {
    Invoke-Nuck10 @"
`$action = New-ScheduledTaskAction -Execute 'tscon.exe' -Argument '$consoleId /dest:console'
`$principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
Register-ScheduledTask -TaskName 'rmstsc-handcheck-tscon' -Action `$action -Principal `$principal -Force | Out-Null
Start-ScheduledTask -TaskName 'rmstsc-handcheck-tscon'
Start-Sleep -Seconds 3
Unregister-ScheduledTask -TaskName 'rmstsc-handcheck-tscon' -Confirm:`$false
query session | Out-String
"@
} else {
    "no console session of test was kept; put test at the console by hand (see the checklist)"
}

if (-not $NoStandalone) {
    Invoke-Nuck10 @'
Start-ScheduledTask -TaskName rmstsc-server-test
Start-Sleep -Seconds 4
Get-Content -LiteralPath C:\rmstsc\server-test.log -ErrorAction SilentlyContinue | Select-Object -First 12
'@
}

$beforeFile = Join-Path $RepoRoot 'target\nuck10-snapshots\last-before-service.txt'
if (-not (Test-Path -LiteralPath $beforeFile)) { throw 'no snapshot name from service-install.ps1; compare by hand with compare.ps1' }
$before = (Get-Content -LiteralPath $beforeFile -Raw).Trim()
$after = 'after-service-' + (Get-Date -Format 'yyyyMMdd-HHmmss')
& (Join-Path $PSScriptRoot 'snapshot.ps1') -Name $after
& (Join-Path $PSScriptRoot 'compare.ps1') -Before $before -After $after
