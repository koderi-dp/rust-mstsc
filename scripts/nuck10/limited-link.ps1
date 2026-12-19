# The headless client inside QUIC through the chaos relay on the laptop, with the link limited
# (plan 7, "the encoder follows the connection"): by default 5 Mbit/s, 10 ms each way, a 50 ms
# queue. Start moving text first (.\motion.ps1 -Kind Full). Prints frames per second, the
# picture's rate through the relay, datagrams the queue dropped, round trip and loss.
#
# Changes on nuck10: nothing. On the laptop: the relay listens on two loopback ports for the run
# and ends with it.
#
#   .\limited-link.ps1 [-Mode Standalone|Service] [-RateMbit 5] [-DelayMs 10] [-QueueMs 50] [-Seconds 40]
#   .\limited-link.ps1 -RateMbit 0      # the same path without a limit, to compare

param(
    [ValidateSet('Standalone', 'Service')][string]$Mode = 'Standalone',
    [double]$RateMbit = 5,
    [int]$DelayMs = 10,
    [int]$QueueMs = 50,
    [int]$Seconds = 40
)
. (Join-Path $PSScriptRoot 'common.ps1')

$m = $Modes[$Mode]
$run = New-RunFolder ("limited-{0}mbit-{1}" -f $RateMbit, $Mode.ToLower())
$fingerprint = Get-ServerFingerprint $Mode
$relayOut = Join-Path $run 'relay.out'
$log = Join-Path $run 'client.log'
$metricsPath = Join-Path $run 'metrics.json'

$relayArgs = @('--upstream', $Nuck10Address, '--tcp-port', $m.TcpPort, '--quic-port', $m.QuicPort, '--delay-ms', $DelayMs, '--queue-ms', $QueueMs, '--seconds', ($Seconds + 60))
if ($RateMbit -gt 0) { $relayArgs += @('--rate-mbit', $RateMbit) }
$relay = $null
$client = $null
try {
    $relay = Start-Process -FilePath (Get-LaptopExe 'rmstsc-chaos-relay') -ArgumentList ($relayArgs | ForEach-Object { [string]$_ }) -NoNewWindow -PassThru -RedirectStandardOutput $relayOut -RedirectStandardError (Join-Path $run 'relay.err')
    $until = (Get-Date).AddSeconds(10)
    while (-not ((Test-Path -LiteralPath $relayOut) -and (Select-String -LiteralPath $relayOut -Pattern '^udp ' -Quiet)) -and (Get-Date) -lt $until) { Start-Sleep -Milliseconds 200 }
    if (-not ((Test-Path -LiteralPath $relayOut) -and (Select-String -LiteralPath $relayOut -Pattern '^udp ' -Quiet))) { throw "the relay did not start; see $run\relay.err" }
    $tcpPort = [int](((Select-String -LiteralPath $relayOut -Pattern '^tcp ').Line -split ':')[-1])
    $udpPort = [int](((Select-String -LiteralPath $relayOut -Pattern '^udp ').Line -split ':')[-1])
    "relay: tcp 127.0.0.1:$tcpPort, udp 127.0.0.1:$udpPort; $(if ($RateMbit -gt 0) { "$RateMbit Mbit/s" } else { 'no rate limit' }), $DelayMs ms each way, queue $QueueMs ms"

    $arguments = Get-ClientArguments -Mode $Mode -Fingerprint $fingerprint -Metrics $metricsPath -Duration $Seconds -TargetHost '127.0.0.1' -Port $tcpPort -QuicPort $udpPort
    $client = Start-WithPassword -Exe (Get-LaptopExe 'rmstsc') -Arguments $arguments -StdErr $log -StdOut (Join-Path $run 'client.out')
    "client running for $Seconds s"
    $null = $client.WaitForExit(($Seconds + 40) * 1000)
} finally {
    if ($client -and -not $client.HasExited) { Stop-Process -Id $client.Id -Force; 'the client was stopped (no metrics written)' }
    if ($relay -and -not $relay.HasExited) { Stop-Process -Id $relay.Id -Force }
}

# Frames per second from the once-a-second summaries, skipping the first 5 s after connecting.
$lines = @(Read-ClientLog $log)
$connected = ($lines | Where-Object { $_.Text -match '\bconnected$' } | Select-Object -First 1)
$rates = @()
foreach ($line in $lines | Where-Object { $_.Text -match 'rmstsc_frames' }) {
    if ($connected -and $line.Time -lt $connected.Time.AddSeconds(5)) { continue }
    if ($line.Text -match 'window_ms=(\d+)' ) { $window = [double]$Matches[1] } else { continue }
    if ($line.Text -match 'graphics_frames=(\d+)' -and $window -gt 0) { $rates += [double]$Matches[1] * 1000 / $window }
}
# The picture's rate through the relay, from its counters (bytes to the client, one per second).
$down = @(Select-String -LiteralPath $relayOut -Pattern 'down_bytes=(\d+)' | ForEach-Object { [double]$_.Matches[0].Groups[1].Value })
$kbits = @()
for ($i = 1; $i -lt $down.Count; $i++) {
    $rate = ($down[$i] - $down[$i - 1]) * 8 / 1000
    if ($rate -gt 0) { $kbits += $rate }
}
$lastCounters = (Select-String -LiteralPath $relayOut -Pattern '^counters ' | Select-Object -Last 1).Line
$metrics = if (Test-Path -LiteralPath $metricsPath) { Get-Content -LiteralPath $metricsPath -Raw | ConvertFrom-Json } else { $null }

$summary = @(
    "Limited link, $Mode server: $(if ($RateMbit -gt 0) { "$RateMbit Mbit/s" } else { 'no limit' }), $DelayMs ms each way, queue $QueueMs ms; client exit code $(if ($client) { $client.ExitCode })"
    ('  frames per second (after the first 5 s): median {0:N1}, lowest {1:N1}, {2} seconds' -f (Get-Median $rates), (($rates | Measure-Object -Minimum).Minimum), $rates.Count)
    ('  picture through the relay: median {0:N0} kbit/s, highest {1:N0} kbit/s (limit {2})' -f (Get-Median $kbits), (($kbits | Measure-Object -Maximum).Maximum), $(if ($RateMbit -gt 0) { "$($RateMbit * 1000) kbit/s; within a fifth over it is the target" } else { 'none' }))
    "  relay at the end: $lastCounters"
)
if ($metrics) {
    $summary += "  metrics: transport=$($metrics.transport) round_trip_ms_min=$($metrics.round_trip_ms_min) round_trip_ms_last=$($metrics.round_trip_ms_last) lost_packets=$($metrics.lost_packets) bytes_in=$($metrics.bytes_in) frames=$($metrics.frames) reconnect_attempts=$($metrics.reconnect_attempts) pauses_ms=[$($metrics.pauses_ms -join ', ')]"
} else {
    $summary += '  no metrics.json'
}
Set-Content -LiteralPath (Join-Path $run 'summary.txt') -Value $summary -Encoding utf8
$summary
"files: $run"
