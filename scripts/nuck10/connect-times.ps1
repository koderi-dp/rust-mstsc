# Time to connect, plan 7's targets table: -Count connects each over TCP alone, inside QUIC, and
# with the QUIC port blocked (the client waits 400 ms, then TCP). Prints the medians and the
# targets: QUIC no more than TCP plus 10 ms; blocked about TCP plus 400 ms.
#
# Each connect is a logon of test (one per run of the client; the server's throttle does not slow
# successful logons). The figure is the client's first_connect_ms (start to connected).
#
# Changes on nuck10, for the blocked series only: block rules rmstsc-handcheck-cut-{In,Out}-UDP on
# the QUIC port and the task rmstsc-handcheck-unblock; removed at the end, also on an error or
# Ctrl+C. Undo by hand: .\unblock.ps1
#
#   .\connect-times.ps1 [-Count 5] [-Mode Standalone|Service]

param(
    [ValidateRange(1, 30)][int]$Count = 5,
    [ValidateSet('Standalone', 'Service')][string]$Mode = 'Standalone'
)
. (Join-Path $PSScriptRoot 'common.ps1')

$m = $Modes[$Mode]
$run = New-RunFolder "connect-$($Mode.ToLower())"
$fingerprint = Get-ServerFingerprint $Mode
$exe = Get-LaptopExe 'rmstsc'

function Measure-Connect([string]$Series, [int]$Index, [switch]$NoOwnTransport) {
    $metricsPath = Join-Path $run "$Series-$Index.json"
    $log = Join-Path $run "$Series-$Index.log"
    $arguments = Get-ClientArguments -Mode $Mode -Fingerprint $fingerprint -Metrics $metricsPath -Duration 4 -NoOwnTransport:$NoOwnTransport
    $client = Start-WithPassword -Exe $exe -Arguments $arguments -StdErr $log -StdOut (Join-Path $run "$Series-$Index.out")
    if (-not $client.WaitForExit(40000)) { Stop-Process -Id $client.Id -Force; throw "client run $Series-$Index did not end; see $log" }
    if (-not (Test-Path -LiteralPath $metricsPath)) { throw "no metrics from $Series-$Index (exit $($client.ExitCode)); see $log" }
    $metrics = Get-Content -LiteralPath $metricsPath -Raw | ConvertFrom-Json
    $transport = if ($metrics.transports) { $metrics.transports -join '+' } else { $metrics.transport }
    '  {0,-8} {1,2}: {2,6} ms  {3}' -f $Series, $Index, $metrics.first_connect_ms, $transport | Out-Host
    [pscustomobject]@{ Series = $Series; Ms = [double]$metrics.first_connect_ms; Transport = $transport }
    Start-Sleep -Seconds 2
}

$results = @()
foreach ($i in 1..$Count) { $results += Measure-Connect 'tcp' $i -NoOwnTransport }
foreach ($i in 1..$Count) { $results += Measure-Connect 'quic' $i }
try {
    $null = Block-ServerPorts -Udp @($m.QuicPort) -WatchdogSeconds (60 * $Count + 120)
    "UDP $($m.QuicPort) blocked"
    foreach ($i in 1..$Count) { $results += Measure-Connect 'blocked' $i }
} finally {
    $null = Unblock-ServerPorts
    "UDP $($m.QuicPort) open again"
}

$summary = @("Time to connect, $Mode server, $Count each (first_connect_ms)")
$median = @{}
foreach ($series in 'tcp', 'quic', 'blocked') {
    $set = @($results | Where-Object Series -eq $series)
    $median[$series] = Get-Median ($set | ForEach-Object Ms)
    $summary += '  {0,-8} median {1,7:N0} ms  min {2,6:N0}  max {3,6:N0}  transports: {4}' -f $series, $median[$series], ($set.Ms | Measure-Object -Minimum).Minimum, ($set.Ms | Measure-Object -Maximum).Maximum, (($set.Transport | Sort-Object -Unique) -join ', ')
}
$summary += '  quic - tcp    = {0:N0} ms (target: 10 ms or less)' -f ($median.quic - $median.tcp)
$summary += '  blocked - tcp = {0:N0} ms (target: about 400, the wait)' -f ($median.blocked - $median.tcp)
Set-Content -LiteralPath (Join-Path $run 'summary.txt') -Value $summary -Encoding utf8
$summary
"files: $run"
