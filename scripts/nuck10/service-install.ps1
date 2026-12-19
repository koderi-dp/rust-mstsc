# Installs the service (Windows sessions) on nuck10 with the own transport, after a snapshot.
#
# Steps: snapshot before-service-<time> (the name is kept in
# target\nuck10-snapshots\last-before-service.txt for service-uninstall.ps1); stops plan 5's
# standalone server; disconnects test's console session (tsdiscon, so a logon does not meet
# Windows' "sign in anyway" prompt; its id is kept in target\nuck10-snapshots\console-session.txt);
# copies the package to C:\Program Files\rmstsc-server; runs
#   rmstsc-server install --firewall --trust-driver-certificate --restart-termservice --own-transport
# (`--own-transport` is what puts QUIC on 4391 and the rule rmstsc-server-QUIC-In; without it the
# service is TCP only); starts the service; shows its ports and log.
#
# Changes on nuck10: everything `install` lists (docs/reference.md, "The service"): the service,
# its three firewall rules, the provider's class, the listener RMSTSC-Tcp, the driver package,
# the certificate in Root and TrustedPublisher, C:\ProgramData\IronRDPDisplay and
# C:\ProgramData\rmstsc-server; TermService restarted (ends every Remote Desktop session there);
# the folder C:\Program Files\rmstsc-server; the standalone server stopped; test's console session
# disconnected. Undo: .\service-uninstall.ps1 (uninstalls, compares with the snapshot, puts test's
# session back at the console, starts the standalone server again).
#
# The package comes from `just windows-sessions-package` (target\windows-sessions).
#
#   .\service-install.ps1 [-Package <folder>]

param([string]$Package = '')
. (Join-Path $PSScriptRoot 'common.ps1')

if (-not $Package) { $Package = Join-Path $RepoRoot 'target\windows-sessions' }
foreach ($part in 'rmstsc-server.exe', 'ironrdp_wtsprotocol_provider.dll', 'driver\IronRdpIdd.inf', 'driver\IronRdpIdd.dll', 'driver\IronRdpIdd.cat', 'driver\rmstsc-driver.cer') {
    if (-not (Test-Path -LiteralPath (Join-Path $Package $part))) { throw "the package lacks $part ($Package): run just windows-sessions-package" }
}

Invoke-Nuck10 @'
if (Get-Service -Name rmstsc-server -ErrorAction SilentlyContinue) { throw 'the service rmstsc-server is installed already' }
if (Test-Path -LiteralPath 'C:\Program Files\rmstsc-server') { throw 'C:\Program Files\rmstsc-server exists already: remove it or uninstall first' }
'@ | Out-Null

$snapshot = 'before-service-' + (Get-Date -Format 'yyyyMMdd-HHmmss')
& (Join-Path $PSScriptRoot 'snapshot.ps1') -Name $snapshot
Set-Content -LiteralPath (Join-Path $RepoRoot 'target\nuck10-snapshots\last-before-service.txt') -Value $snapshot -Encoding utf8

# The standalone server off, test's console session disconnected (its id kept).
$console = Invoke-Nuck10 @'
Get-Process -Name rmstsc-server -ErrorAction SilentlyContinue | Stop-Process -Force
$line = (query session | Out-String) -split "`n" | Where-Object { $_ -match '^\s*>?console\s+test\s+(\d+)' } | Select-Object -First 1
if ($line -and $line -match '^\s*>?console\s+test\s+(\d+)') {
    $id = $Matches[1]
    tsdiscon $id
    "console-session $id"
} else { 'console-session none' }
'@
$consoleId = (($console | Select-String -Pattern '^console-session (\S+)').Matches[0].Groups[1].Value)
Set-Content -LiteralPath (Join-Path $RepoRoot 'target\nuck10-snapshots\console-session.txt') -Value $consoleId -Encoding utf8
"test's console session: $consoleId (disconnected)"

Invoke-Nuck10 "Remove-Item -LiteralPath C:\rmstsc\handcheck\package -Recurse -Force -ErrorAction SilentlyContinue; New-Item -ItemType Directory -Force -Path C:\rmstsc\handcheck | Out-Null" | Out-Null
Copy-ToNuck10 -Local $Package -Remote 'C:/rmstsc/handcheck/package' -Recurse
Invoke-Nuck10 @'
Copy-Item -LiteralPath C:\rmstsc\handcheck\package -Destination 'C:\Program Files\rmstsc-server' -Recurse
Remove-Item -LiteralPath C:\rmstsc\handcheck\package -Recurse -Force
$exe = 'C:\Program Files\rmstsc-server\rmstsc-server.exe'
& $exe install --firewall --trust-driver-certificate --restart-termservice --own-transport
if ($LASTEXITCODE -ne 0) { throw "install failed (exit $LASTEXITCODE)" }
Start-Service -Name rmstsc-server
Start-Sleep -Seconds 4
'service: ' + (Get-Service -Name rmstsc-server).Status
'TCP 3391 listening: ' + [bool](Get-NetTCPConnection -LocalPort 3391 -State Listen -ErrorAction SilentlyContinue)
'UDP 4391 open: ' + [bool](Get-NetUDPEndpoint -LocalPort 4391 -ErrorAction SilentlyContinue)
Get-NetFirewallRule | Where-Object { $_.Name -like 'rmstsc-server-*' -or $_.DisplayName -like 'rmstsc-server-*' } | ForEach-Object { 'rule ' + $_.DisplayName + ' ' + $_.Enabled }
Get-Content -LiteralPath C:\ProgramData\rmstsc-server\service.log -ErrorAction SilentlyContinue | Select-Object -Last 15
'@
