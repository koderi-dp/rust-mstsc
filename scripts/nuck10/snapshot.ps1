# Takes a snapshot of what the service's install touches on nuck10, into
# target\nuck10-snapshots\<Name>\ on the laptop, one text file per comparison.
#
# Changes on nuck10: nothing (reads only; writes no file there). Undo: delete the folder on the
# laptop.
#
# The eleven comparisons of plan 6 (docs/verification.md, "Plan 6: install, uninstall and
# recover"): the WinStations and TermService registry keys, the provider's COM class, the driver
# store's list, services, firewall rules, the Root and TrustedPublisher stores' thumbprints, the two
# directories (C:\ProgramData\IronRDPDisplay, C:\ProgramData\rmstsc-server), the Ctrl+Alt+Del
# policy. Added for plan 7: our firewall rules with their ports (the QUIC rules among them), and
# the program's folder C:\Program Files\rmstsc-server. Informational only (compare.ps1 shows them
# but does not count them): sessions and our scheduled tasks.
#
#   .\snapshot.ps1 -Name before-service

param(
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9._-]+$')][string]$Name,
    [switch]$Force
)
. (Join-Path $PSScriptRoot 'common.ps1')

$dir = Join-Path $RepoRoot "target\nuck10-snapshots\$Name"
if ((Test-Path -LiteralPath $dir) -and -not $Force) { throw "snapshot '$Name' exists already ($dir); pick another name or pass -Force" }
New-Item -ItemType Directory -Force -Path $dir | Out-Null

# Dumps a registry key and its subkeys: values sorted, binary as hex, no timestamps.
$dumpKey = @'
function Write-Key([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { "ABSENT $Path"; return }
    try { $key = Get-Item -LiteralPath $Path } catch { "DENIED $Path"; return }
    "[$($key.Name)]"
    foreach ($n in ($key.GetValueNames() | Sort-Object)) {
        $v = $key.GetValue($n, $null, 'DoNotExpandEnvironmentNames')
        if ($v -is [byte[]]) { $v = ($v | ForEach-Object { $_.ToString('x2') }) -join '' }
        elseif ($v -is [array]) { $v = $v -join '|' }
        '  {0} ({1}) = {2}' -f $n, $key.GetValueKind($n), $v
    }
    $children = @()
    try { $children = @(Get-ChildItem -LiteralPath $Path | Sort-Object PSChildName) } catch { "  DENIED children of $Path" }
    foreach ($c in $children) { Write-Key $c.PSPath }
}
'@

# Lists a directory: its access list and every file below it with its size.
$dumpDir = @'
function Write-Dir([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { "ABSENT $Path"; return }
    "DIR $Path"
    "  SDDL $((Get-Acl -LiteralPath $Path).Sddl)"
    Get-ChildItem -LiteralPath $Path -Recurse -Force | Sort-Object FullName | ForEach-Object {
        $relative = $_.FullName.Substring($Path.Length)
        if ($_.PSIsContainer) { "  $relative\" } else { '  {0} {1}' -f $relative, $_.Length }
    }
}
'@

$items = [ordered]@{
    '01-winstations.txt'       = $dumpKey + "`nWrite-Key 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations'"
    '02-termservice.txt'       = $dumpKey + "`nWrite-Key 'HKLM:\SYSTEM\CurrentControlSet\Services\TermService'"
    '03-provider-class.txt'    = $dumpKey + "`nWrite-Key 'HKLM:\SOFTWARE\Classes\CLSID\{89C7ED1E-25E5-4B15-8F52-AE6DF4A5CEAF}'"
    '04-driver-store.txt'      = "pnputil /enum-drivers"
    '05-services.txt'          = "Get-Service | ForEach-Object { '{0} | {1}' -f (`$_.Name -replace '_[0-9a-f]{4,8}$', '_<user>'), `$_.StartType } | Sort-Object -Unique"
    '06-firewall-rules.txt'    = "Get-NetFirewallRule | ForEach-Object { '{0} | {1} | {2} | {3} | {4}' -f `$_.Name, `$_.DisplayName, `$_.Enabled, `$_.Direction, `$_.Action } | Sort-Object"
    '07-cert-root.txt'         = "Get-ChildItem Cert:\LocalMachine\Root | ForEach-Object { '{0} {1}' -f `$_.Thumbprint, `$_.Subject } | Sort-Object"
    '08-cert-trustedpublisher.txt' = "Get-ChildItem Cert:\LocalMachine\TrustedPublisher | ForEach-Object { '{0} {1}' -f `$_.Thumbprint, `$_.Subject } | Sort-Object"
    '09-dir-ironrdpdisplay.txt' = $dumpDir + "`nWrite-Dir 'C:\ProgramData\IronRDPDisplay'"
    '10-dir-programdata.txt'   = $dumpDir + "`nWrite-Dir 'C:\ProgramData\rmstsc-server'"
    '11-sas-policy.txt'        = "`$p = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -Name SoftwareSASGeneration -ErrorAction SilentlyContinue; if (`$p) { 'SoftwareSASGeneration = ' + `$p.SoftwareSASGeneration } else { 'SoftwareSASGeneration absent' }"
    '12-rmstsc-rules.txt'      = "Get-NetFirewallRule | Where-Object { `$_.Name -like '*rmstsc*' -or `$_.DisplayName -like '*rmstsc*' } | ForEach-Object { `$f = `$_ | Get-NetFirewallPortFilter; '{0} | {1} | {2} | {3} | {4} | {5} {6}' -f `$_.Name, `$_.DisplayName, `$_.Enabled, `$_.Direction, `$_.Action, `$f.Protocol, (`$f.LocalPort -join ',') } | Sort-Object"
    '13-dir-program.txt'       = $dumpDir + "`nWrite-Dir 'C:\Program Files\rmstsc-server'"
    'info-sessions.txt'        = "query session | Out-String"
    'info-tasks.txt'           = "Get-ScheduledTask | Where-Object { `$_.TaskName -like 'rmstsc*' } | ForEach-Object { '{0} {1}' -f `$_.TaskName, `$_.State } | Sort-Object"
}

foreach ($file in $items.Keys) {
    $lines = Invoke-Nuck10 $items[$file]
    Set-Content -LiteralPath (Join-Path $dir $file) -Value $lines -Encoding utf8
    '{0,-32} {1,6} lines' -f $file, @($lines).Count
}
Set-Content -LiteralPath (Join-Path $dir 'taken.txt') -Value ("taken {0:o} (laptop, UTC)" -f [DateTime]::UtcNow) -Encoding utf8
"snapshot: $dir"
