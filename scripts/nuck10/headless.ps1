# The headless client against nuck10 inside QUIC for -Seconds, for what a person does meanwhile
# (Wi-Fi off and on, Wi-Fi to a cable, a second client). It watches the laptop's own IPv4
# addresses four times a second, so the summary can say how long after the laptop had an address
# again the session resumed (target: picture within 2 s, no reconnect).
#
# Needs SSH only at the start (the certificate's fingerprint); Wi-Fi may go off afterwards.
#
# Changes on nuck10: a logon of test (the server's session). Nothing else.
#
#   .\headless.ps1 -Seconds 120 [-Mode Standalone|Service]

param(
    [ValidateRange(10, 3600)][int]$Seconds = 120,
    [ValidateSet('Standalone', 'Service')][string]$Mode = 'Standalone'
)
. (Join-Path $PSScriptRoot 'common.ps1')

$run = New-RunFolder "headless-$($Mode.ToLower())"
$log = Join-Path $run 'client.log'
$metricsPath = Join-Path $run 'metrics.json'
$fingerprint = Get-ServerFingerprint $Mode

function Get-Addresses {
    @(Get-NetIPAddress -AddressFamily IPv4 -AddressState Preferred -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' } |
        ForEach-Object { "$($_.InterfaceAlias)=$($_.IPAddress)" } | Sort-Object) -join ', '
}

$client = $null
$changes = @()
try {
    $arguments = Get-ClientArguments -Mode $Mode -Fingerprint $fingerprint -Metrics $metricsPath -Duration $Seconds
    $client = Start-WithPassword -Exe (Get-LaptopExe 'rmstsc') -Arguments $arguments -StdErr $log -StdOut (Join-Path $run 'client.out')
    "client running for $Seconds s; do the step now"
    $last = $null
    while (-not $client.HasExited) {
        $now = Get-Addresses
        if ($now -ne $last) {
            $changes += [pscustomobject]@{ Time = [DateTime]::UtcNow; Addresses = $now }
            '{0:HH:mm:ss.f} addresses: {1}' -f [DateTime]::UtcNow, $(if ($now) { $now } else { 'none' })
            $last = $now
        }
        Start-Sleep -Milliseconds 250
    }
} finally {
    if ($client -and -not $client.HasExited) { Stop-Process -Id $client.Id -Force; 'the client was stopped (no metrics written)' }
}

$lines = @(Read-ClientLog $log)
$summary = @("Headless, $Mode server, $Seconds s; client exit code $(if ($client) { $client.ExitCode })")
$summary += '  timeline (UTC):'
$events = @($lines | Where-Object { $_.Text -match 'connect|paused|resumed|stopped|transport' } | ForEach-Object { [pscustomobject]@{ Time = $_.Time; Text = $_.Text } })
$events += $changes | ForEach-Object { [pscustomobject]@{ Time = $_.Time; Text = "laptop addresses: $(if ($_.Addresses) { $_.Addresses } else { 'none' })" } }
$summary += $events | Sort-Object Time | ForEach-Object { '    {0:HH:mm:ss.fff} {1}' -f $_.Time, $_.Text }
# Each resume after the laptop got an address back.
$back = @($changes | Select-Object -Skip 1 | Where-Object { $_.Addresses })
foreach ($change in $back) {
    $resumed = $lines | Where-Object { $_.Time -ge $change.Time -and $_.Text -match '\bresumed$|\bconnected$' } | Select-Object -First 1
    $picture = $lines | Where-Object { $_.Time -ge $change.Time -and $_.Text -match 'rmstsc_frames' } | Select-Object -First 1
    $summary += '  after addresses changed at {0:HH:mm:ss.f}: resumed or connected after {1}, picture after {2} (target: 2 s)' -f $change.Time, (Format-Seconds $change.Time $(if ($resumed) { $resumed.Time })), (Format-Seconds $change.Time $(if ($picture) { $picture.Time }))
}
if (Test-Path -LiteralPath $metricsPath) {
    $metrics = Get-Content -LiteralPath $metricsPath -Raw | ConvertFrom-Json
    $summary += "  metrics: connects=$($metrics.connects) reconnect_attempts=$($metrics.reconnect_attempts) outages_ms=[$($metrics.outages_ms -join ', ')] pauses_ms=[$($metrics.pauses_ms -join ', ')] transports=[$($metrics.transports -join ', ')] stop_reason=$($metrics.stop_reason) server_end_reason=$($metrics.server_end_reason)"
} else {
    $summary += '  no metrics.json'
}
Set-Content -LiteralPath (Join-Path $run 'summary.txt') -Value $summary -Encoding utf8
$summary
"files: $run"
