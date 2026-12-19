# Builds plan 5's standalone server for x64 and deploys it on nuck10 with the own transport on
# (QUIC on UDP 4390), then starts it in test's console session.
#
# Changes on nuck10:
#   - C:\rmstsc\rmstsc-server.exe replaced; C:\rmstsc\start-server.cmd rewritten with
#     `--own-transport --quic-port 4390`. The first run keeps both as they were in
#     C:\rmstsc\before-plan7\ (never overwritten afterwards);
#   - the firewall rule rmstsc-server-test-QUIC-In (inbound UDP 4390, allow), if missing;
#   - the server process stopped and started again (scheduled task rmstsc-server-test).
# Undo: .\deploy-standalone.ps1 -Restore (puts both files back from before-plan7, removes the
# rule, starts the server again).
#
# Needs test logged on at nuck10's console (see docs/hand-checks/plan7.md); the server cannot
# capture otherwise. Refuses while the service rmstsc-server is installed: both have the same
# process name.
#
#   .\deploy-standalone.ps1 [-SkipBuild] | -Restore

param([switch]$SkipBuild, [switch]$Restore)
. (Join-Path $PSScriptRoot 'common.ps1')

$rule = 'rmstsc-server-test-QUIC-In'
$quicPort = $Modes.Standalone.QuicPort

$stop = @'
if (Get-Service -Name rmstsc-server -ErrorAction SilentlyContinue) { throw 'the service rmstsc-server is installed: uninstall it first (service-uninstall.ps1)' }
Get-Process -Name rmstsc-server -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Seconds 5
'@

$start = @'
$sessions = (query session | Out-String)
if ($sessions -notmatch '(?m)^\s*>?console\s+test\s') { 'warning: test is not at the console; the server will not capture (see the checklist)' }
Start-ScheduledTask -TaskName rmstsc-server-test
Start-Sleep -Seconds 4
Get-Content -LiteralPath C:\rmstsc\server-test.log -ErrorAction SilentlyContinue | Select-Object -First 25
'@

if ($Restore) {
    Invoke-Nuck10 @"
if (-not (Test-Path -LiteralPath C:\rmstsc\before-plan7\rmstsc-server.exe)) { throw 'nothing to restore: C:\rmstsc\before-plan7 is missing' }
$stop
Copy-Item -LiteralPath C:\rmstsc\before-plan7\rmstsc-server.exe, C:\rmstsc\before-plan7\start-server.cmd -Destination C:\rmstsc -Force
Remove-NetFirewallRule -Name '$rule' -ErrorAction SilentlyContinue
'restored C:\rmstsc\rmstsc-server.exe and start-server.cmd; rule $rule removed'
$start
"@
    return
}

$exe = Join-Path $RepoRoot 'target\x86_64-pc-windows-msvc\release\rmstsc-server.exe'
if (-not $SkipBuild) {
    Push-Location $RepoRoot
    try {
        cargo build --release -p rmstsc-server --target x86_64-pc-windows-msvc
        if ($LASTEXITCODE -ne 0) { throw 'the build failed' }
    } finally { Pop-Location }
}
if (-not (Test-Path -LiteralPath $exe)) { throw "not built: $exe" }

Invoke-Nuck10 @"
New-Item -ItemType Directory -Force -Path C:\rmstsc\before-plan7 | Out-Null
foreach (`$f in 'rmstsc-server.exe', 'start-server.cmd') {
    if (-not (Test-Path -LiteralPath "C:\rmstsc\before-plan7\`$f")) { Copy-Item -LiteralPath "C:\rmstsc\`$f" -Destination C:\rmstsc\before-plan7 }
}
$stop
"@
Copy-ToNuck10 -Local $exe -Remote 'C:/rmstsc/rmstsc-server.exe'
Invoke-Nuck10 @"
`$cmd = "@echo off``r``nC:\rmstsc\rmstsc-server.exe --own-transport --quic-port $quicPort > C:\rmstsc\server-test.log 2>&1``r``n"
[System.IO.File]::WriteAllText('C:\rmstsc\start-server.cmd', `$cmd, [System.Text.Encoding]::ASCII)
if (-not (Get-NetFirewallRule -Name '$rule' -ErrorAction SilentlyContinue)) {
    New-NetFirewallRule -Name '$rule' -DisplayName '$rule' -Direction Inbound -Action Allow -Protocol UDP -LocalPort $quicPort | Out-Null
    'rule $rule added (inbound UDP $quicPort)'
}
$start
"@
