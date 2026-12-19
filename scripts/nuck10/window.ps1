# Opens the window client against nuck10 inside QUIC, logged on as test, with the info panel's
# rows logged every 5 s (--log-info-panel) and the frame path once a second (--log-graphics).
# For the parts a person must watch: 60 frames per second by eye, the clipboard, sound, typing,
# the lock screen. When the window is closed it prints the last value of each info panel row and
# the frames presented per second.
#
# Changes on nuck10: a logon of test (the server's session; in the service a Windows session).
# Nothing else. On the laptop: the run's folder under target\nuck10-runs.
#
#   .\window.ps1 [-Mode Standalone|Service] [-Extra '--no-own-transport']

param(
    [ValidateSet('Standalone', 'Service')][string]$Mode = 'Standalone',
    [string[]]$Extra = @()
)
. (Join-Path $PSScriptRoot 'common.ps1')

$m = $Modes[$Mode]
$run = New-RunFolder "window-$($Mode.ToLower())"
$log = Join-Path $run 'window.log'
$fingerprint = Get-ServerFingerprint $Mode
$arguments = @($Nuck10Address, '--port', $m.TcpPort, '--user', $TestUser, '--cert-sha256', $fingerprint, '--log-info-panel', '--log-graphics')
if ($Extra -notcontains '--no-own-transport') { $arguments += '--own-transport' }
$arguments += $Extra
$window = Start-WithPassword -Exe (Get-LaptopExe 'rmstsc-gui') -Arguments ($arguments | ForEach-Object { [string]$_ }) -StdErr $log -StdOut (Join-Path $run 'window.out') -Window
"the window is open (process $($window.Id)); close it when done. Log: $log"
$window.WaitForExit()

$lines = @(Read-ClientLog $log)
$rows = [ordered]@{}
foreach ($line in $lines | Where-Object { $_.Text -match 'info panel' }) {
    if ($line.Text -match 'section=("[^"]*"|\S+)\s+row=("[^"]*"|\S+)\s+value=(.*?)\s*$') {
        $rows["$($Matches[1].Trim('"')) / $($Matches[2].Trim('"'))"] = $Matches[3]
    }
}
$summary = @("Window, $Mode server, exit code $($window.ExitCode); $(@($lines).Count) log lines")
$summary += '  info panel, last values:'
$summary += $rows.Keys | ForEach-Object { '    {0,-40} {1}' -f $_, $rows[$_] }
# The window's own summary ("Window frames"): redraws in each window of about a second.
$presented = @($lines | Where-Object { $_.Text -match 'Window frames' -and $_.Text -match 'window_ms=(\d+)' } | ForEach-Object {
    $ms = [double]([regex]::Match($_.Text, 'window_ms=(\d+)').Groups[1].Value)
    $redraws = [double]([regex]::Match($_.Text, '\bredraws=(\d+)').Groups[1].Value)
    if ($ms -gt 0) { $redraws * 1000 / $ms }
})
if ($presented.Count -gt 0) {
    $summary += ('  window redraws per second: median {0:N0}, lowest {1:N0}, {2} seconds' -f (Get-Median $presented), ($presented | Measure-Object -Minimum).Minimum, $presented.Count)
} else {
    $summary += '  window redraws per second: no summary found in the log (see window.log, rmstsc_frames lines)'
}
if (@($lines).Count -eq 0) { $summary += '  the log is empty: start rmstsc-gui from a terminal instead to see its output' }
Set-Content -LiteralPath (Join-Path $run 'summary.txt') -Value $summary -Encoding utf8
$summary
"files: $run"
