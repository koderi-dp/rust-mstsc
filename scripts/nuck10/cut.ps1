# A link cut of -Seconds against nuck10 while the headless client runs inside QUIC, and the
# figures of plan 7's targets table: when the pause showed, when packets and the picture came back
# after the ports opened, reconnects and outages, and (service) Windows' session log.
#
# Changes on nuck10, for the cut only: block rules rmstsc-handcheck-cut-{In,Out}-{TCP,UDP} on the
# server's ports (TCP and UDP of the RDP port, UDP of the QUIC port) and the one-shot SYSTEM task
# rmstsc-handcheck-unblock that removes them if this script never gets to. Both are removed at the
# end, also on an error or Ctrl+C. Undo by hand: .\unblock.ps1
#
# Files on the laptop: target\nuck10-runs\<time>-cut<N>-<mode>\ (client log, metrics.json, the
# server log appended during the run, summary.txt).
#
#   .\cut.ps1 -Seconds 26                  # plan 5's server (standalone)
#   .\cut.ps1 -Seconds 26 -Mode Service    # the service, Windows session
#   .\cut.ps1 -Seconds 96 -Mode Service

param(
    [Parameter(Mandatory)][ValidateRange(1, 600)][int]$Seconds,
    [ValidateSet('Standalone', 'Service')][string]$Mode = 'Standalone',
    [int]$Lead = 15,
    [int]$Tail = 25
)
. (Join-Path $PSScriptRoot 'common.ps1')

$m = $Modes[$Mode]
$run = New-RunFolder "cut$Seconds-$($Mode.ToLower())"
$log = Join-Path $run 'client.log'
$metricsPath = Join-Path $run 'metrics.json'
$fingerprint = Get-ServerFingerprint $Mode
$serverOffset = Get-Nuck10FileLength $m.Log
$startUtc = [DateTime]::UtcNow
$connectAllowance = 20
$duration = $connectAllowance + $Lead + $Seconds + $Tail

$client = $null
$blockedAt = $null
$openedAt = $null
try {
    $arguments = Get-ClientArguments -Mode $Mode -Fingerprint $fingerprint -Metrics $metricsPath -Duration $duration
    $client = Start-WithPassword -Exe (Get-LaptopExe 'rmstsc') -Arguments $arguments -StdErr $log -StdOut (Join-Path $run 'client.out')
    if (-not (Wait-Connected -Process $client -Log $log -Seconds $connectAllowance)) { throw "the client did not connect within $connectAllowance s; see $log" }
    "connected; $Lead s of picture before the cut"
    Start-Sleep -Seconds $Lead
    try {
        $blockedAt = Block-ServerPorts -Tcp @($m.TcpPort) -Udp @($m.TcpPort, $m.QuicPort) -WatchdogSeconds ($Seconds + 120)
        "ports $($m.TcpPort)/tcp+udp and $($m.QuicPort)/udp blocked at $($blockedAt.ToString('HH:mm:ss.f')) UTC for $Seconds s"
        Start-Sleep -Seconds $Seconds
    } finally {
        $openedAt = Unblock-ServerPorts
        "ports open again at $($openedAt.ToString('HH:mm:ss.f')) UTC"
    }
    "waiting for the client to finish (about $Tail s)"
    $null = $client.WaitForExit(($duration + 30) * 1000)
} finally {
    if ($client -and -not $client.HasExited) { Stop-Process -Id $client.Id -Force; 'the client was stopped (no metrics written)' }
}

# The figures.
$lines = @(Read-ClientLog $log)
# The time of the first client log line at or after $when that matches $pattern ($null if none).
function Find-After($when, [string]$pattern) {
    if ($null -eq $when) { return $null }
    $hit = $lines | Where-Object { $_.Time -ge $when -and $_.Text -match $pattern } | Select-Object -First 1
    if ($hit) { $hit.Time } else { $null }
}
$paused = Find-After $blockedAt 'paused:'
$resumed = Find-After $openedAt '\bresumed$'
$picture = Find-After $openedAt 'rmstsc_frames'
$reconnect = Find-After $blockedAt 'reconnecting'
$metrics = if (Test-Path -LiteralPath $metricsPath) { Get-Content -LiteralPath $metricsPath -Raw | ConvertFrom-Json } else { $null }

$summary = @(
    "Cut of $Seconds s, $Mode server ($($m.TcpPort)/$($m.QuicPort)), client exit code $(if ($client) { $client.ExitCode })"
    "  pause shown after the cut:        $(Format-Seconds $blockedAt $paused)   (target: within 4 s)"
    "  packets back after ports opened:  $(Format-Seconds $openedAt $resumed)"
    "  picture back after ports opened:  $(Format-Seconds $openedAt $picture)   (target 26 s: within 1 s; first frame summary, about 1 s resolution)"
    "  reconnect started after the cut:  $(Format-Seconds $blockedAt $reconnect)   (target 26 s: none)"
)
if ($metrics) {
    $summary += @(
        "  metrics: connects=$($metrics.connects) reconnect_attempts=$($metrics.reconnect_attempts) outages_ms=[$($metrics.outages_ms -join ', ')] pauses_ms=[$($metrics.pauses_ms -join ', ')]"
        "           transports=[$($metrics.transports -join ', ')] transport=$($metrics.transport) round_trip_ms_min=$($metrics.round_trip_ms_min) lost_packets=$($metrics.lost_packets) frames=$($metrics.frames)"
        "           stop_reason=$($metrics.stop_reason) server_end_reason=$($metrics.server_end_reason)"
    )
} else {
    $summary += '  no metrics.json (the client did not end by itself)'
}
$summary += '  client log (events):'
$summary += $lines | Where-Object { $_.Text -match 'connect|paused|resumed|stopped|transport' } | ForEach-Object { '    {0:HH:mm:ss.fff} {1}' -f $_.Time, $_.Text }
$expect = if ($Seconds -le 60) { 'no reconnect; no logon or reconnection in Windows'' log' } else { 'Windows told the connection broke about 75 s after the stall began; a new logon joins the same session' }
$summary += "  expected: $expect"

$serverLines = Read-Nuck10FileFrom $m.Log $serverOffset
Set-Content -LiteralPath (Join-Path $run 'server.log') -Value $serverLines -Encoding utf8
if ($Mode -eq 'Service') {
    $events = @(Get-SessionEvents $startUtc)
    Set-Content -LiteralPath (Join-Path $run 'windows-sessions.txt') -Value $events -Encoding utf8
    $summary += "  Windows' session log since the start (nuck10 local time):"
    $summary += $events | ForEach-Object { "    $_" }
}
$summary += "  server log appended: $(@($serverLines -split "`n").Count) lines in server.log"
Set-Content -LiteralPath (Join-Path $run 'summary.txt') -Value $summary -Encoding utf8
$summary
"files: $run"
