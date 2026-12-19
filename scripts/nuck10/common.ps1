# Shared by the hand-check scripts for plan 7 (dot-sourced: `. $PSScriptRoot\common.ps1`).
#
# Changes nothing on nuck10 by itself. It knows how to reach nuck10 (Windows OpenSSH with the
# Administrator key; Git Bash's ssh rejects the key), where each server mode listens, how to start
# our clients with the test account's password, and how to cut the server's ports for a while.
#
# The password: read from rdp_host.txt (line `pass:...`) only into RMSTSC_PASSWORD of the client
# process being started, removed from this process's environment straight after. It is never
# printed, logged, written to a file or passed as an argument.
#
# The block rules made by Block-ServerPorts are named rmstsc-handcheck-cut-* (group
# rmstsc-handcheck-cut). Each script removes them in a finally block; a one-shot SYSTEM task on
# nuck10 (rmstsc-handcheck-unblock) removes them too if the laptop never comes back. By hand:
#   Remove-NetFirewallRule -Group rmstsc-handcheck-cut; Unregister-ScheduledTask rmstsc-handcheck-unblock

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Nuck10Host = 'nuck10'
$Nuck10Address = '192.168.8.201'
$Nuck10User = 'Administrator'
$Nuck10Key = Join-Path $HOME '.ssh\nuck10_admin_ed25519'
$SshExe = 'C:\Windows\System32\OpenSSH\ssh.exe'
$ScpExe = 'C:\Windows\System32\OpenSSH\scp.exe'
$TestUser = 'test'
$CutGroup = 'rmstsc-handcheck-cut'
$UnblockTask = 'rmstsc-handcheck-unblock'

# Where each server mode listens and logs. The QUIC port is the RDP port plus 1000 in both.
$Modes = @{
    Standalone = @{
        TcpPort = 3390; QuicPort = 4390
        Log = 'C:\rmstsc\server-test.log'
        Cert = 'C:\Users\test\AppData\Local\rmstsc-server\server-cert.pem'
    }
    Service = @{
        TcpPort = 3391; QuicPort = 4391
        Log = 'C:\ProgramData\rmstsc-server\service.log'
        Cert = 'C:\ProgramData\rmstsc-server\server-cert.pem'
    }
}

# A PowerShell single-quoted literal of $Value, for values put into a script run on nuck10.
function ConvertTo-PsLiteral([string]$Value) {
    "'" + ($Value -replace "'", "''") + "'"
}

# Runs $Script in Windows PowerShell on nuck10 as Administrator and returns its output lines.
# The script goes on standard input (no length limit, nothing on the command line); a small
# bootstrap runs it. A failure in it (or a non-zero exit) throws here unless -AllowFailure.
function Invoke-Nuck10 {
    param([Parameter(Mandatory)][string]$Script, [switch]$AllowFailure)
    $prelude = "`$ProgressPreference = 'SilentlyContinue'`n`$ErrorActionPreference = 'Stop'`n"
    $bootstrap = '$ProgressPreference = ''SilentlyContinue''; $s = [Console]::In.ReadToEnd(); try { & ([scriptblock]::Create($s)) } catch { [Console]::Error.WriteLine($_.ToString()); exit 1 }; exit 0'
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($bootstrap))
    $output = ($prelude + $Script) | & $SshExe -i $Nuck10Key -o PreferredAuthentications=publickey -o BatchMode=yes -o ConnectTimeout=10 "$Nuck10User@$Nuck10Host" "powershell -NoProfile -NonInteractive -EncodedCommand $encoded"
    $code = $LASTEXITCODE
    if ($code -ne 0 -and -not $AllowFailure) {
        throw "the command on nuck10 failed (exit $code); its error is printed above"
    }
    $output
}

# Copies a local file to nuck10 (remote path with forward slashes and no spaces).
function Copy-ToNuck10 {
    param([Parameter(Mandatory)][string]$Local, [Parameter(Mandatory)][string]$Remote, [switch]$Recurse)
    $flags = @('-i', $Nuck10Key, '-o', 'PreferredAuthentications=publickey', '-o', 'BatchMode=yes', '-q')
    if ($Recurse) { $flags += '-r' }
    & $ScpExe @flags $Local "${Nuck10User}@${Nuck10Host}:$Remote"
    if ($LASTEXITCODE -ne 0) { throw "scp of $Local to nuck10 failed (exit $LASTEXITCODE)" }
}

# The test account's password from rdp_host.txt. Only for Start-WithPassword; never print it.
function Read-TestPassword {
    $file = Join-Path $RepoRoot 'rdp_host.txt'
    if (-not (Test-Path -LiteralPath $file)) { throw "rdp_host.txt is missing in $RepoRoot" }
    foreach ($line in Get-Content -LiteralPath $file) {
        $colon = $line.IndexOf(':')
        if ($colon -gt 0 -and $line.Substring(0, $colon).Trim() -eq 'pass') {
            return $line.Substring($colon + 1).TrimEnd("`r", "`n")
        }
    }
    throw "rdp_host.txt has no 'pass:' line"
}

# Starts $Exe with $Arguments and the password in RMSTSC_PASSWORD (of the child only).
function Start-WithPassword {
    param(
        [Parameter(Mandatory)][string]$Exe,
        [Parameter(Mandatory)][string[]]$Arguments,
        [Parameter(Mandatory)][string]$StdErr,
        [Parameter(Mandatory)][string]$StdOut,
        [switch]$Window
    )
    $env:RMSTSC_PASSWORD = Read-TestPassword
    try {
        $start = @{ FilePath = $Exe; ArgumentList = $Arguments; PassThru = $true; RedirectStandardError = $StdErr; RedirectStandardOutput = $StdOut }
        if (-not $Window) { $start.NoNewWindow = $true }
        $process = Start-Process @start
    } finally {
        Remove-Item Env:RMSTSC_PASSWORD -ErrorAction SilentlyContinue
    }
    $null = $process.Handle # keeps the exit code readable after the process ends
    $process
}

# A program built on the laptop: target\release\<name>.exe, else target\debug\<name>.exe.
function Get-LaptopExe([string]$Name) {
    foreach ($build in 'release', 'debug') {
        $path = Join-Path $RepoRoot "target\$build\$Name.exe"
        if (Test-Path -LiteralPath $path) { return $path }
    }
    throw "$Name.exe is not built: cargo build --release -p $(if ($Name -eq 'rmstsc-chaos-relay') { 'rmstsc-chaos' } else { $Name })"
}

# The SHA-256 fingerprint of the server's certificate (64 lower-case hex digits), read on nuck10.
function Get-ServerFingerprint([string]$Mode) {
    $cert = ConvertTo-PsLiteral $Modes[$Mode].Cert
    $lines = Invoke-Nuck10 @"
`$c = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $cert
`$h = [System.Security.Cryptography.SHA256]::Create().ComputeHash(`$c.RawData)
-join (`$h | ForEach-Object { `$_.ToString('x2') })
"@
    $fingerprint = ([string]($lines | Select-Object -Last 1)).Trim()
    if ($fingerprint -notmatch '^[0-9a-f]{64}$') { throw "no certificate fingerprint for $Mode ($($Modes[$Mode].Cert))" }
    $fingerprint
}

# A new folder for one run's files: target\nuck10-runs\<time>-<what>.
function New-RunFolder([string]$What) {
    $dir = Join-Path $RepoRoot ("target\nuck10-runs\{0}-{1}" -f (Get-Date -Format 'yyyyMMdd-HHmmss'), $What)
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $dir
}

# The headless client's arguments for a run against nuck10 (or a relay on the laptop).
function Get-ClientArguments {
    param(
        [Parameter(Mandatory)][string]$Mode,
        [Parameter(Mandatory)][string]$Fingerprint,
        [Parameter(Mandatory)][string]$Metrics,
        [Parameter(Mandatory)][int]$Duration,
        [string]$TargetHost = $Nuck10Address,
        [int]$Port = 0,
        [int]$QuicPort = 0,
        [switch]$NoOwnTransport
    )
    if ($Port -eq 0) { $Port = $Modes[$Mode].TcpPort }
    $list = @($TargetHost, '--port', $Port, '--user', $TestUser, '--cert-sha256', $Fingerprint, '--metrics', "`"$Metrics`"", '--duration', $Duration, '--h264', '--log-graphics')
    if ($NoOwnTransport) {
        $list += '--no-own-transport'
    } else {
        $list += '--own-transport'
        if ($QuicPort -ne 0) { $list += @('--quic-port', $QuicPort) }
    }
    $list | ForEach-Object { [string]$_ }
}

# One line of our clients' log: its time (UTC), level and text. ANSI colours removed.
function Read-ClientLog([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return @() }
    foreach ($raw in Get-Content -LiteralPath $Path) {
        $line = $raw -replace "\x1b\[[0-9;]*m", ''
        if ($line -match '^(\d{4}-\d\d-\d\dT[\d:.]+Z)\s+(\w+)\s+(.*)$') {
            [pscustomobject]@{
                Time = [DateTime]::Parse($Matches[1], [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::AdjustToUniversal)
                Level = $Matches[2]
                Text = $Matches[3]
            }
        }
    }
}

# Waits until the client's log says "connected" (true) or the process ends or $Seconds pass.
function Wait-Connected {
    param([Parameter(Mandatory)]$Process, [Parameter(Mandatory)][string]$Log, [int]$Seconds = 30)
    $until = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $until -and -not $Process.HasExited) {
        if (Read-ClientLog $Log | Where-Object { $_.Text -match '\bconnected$' }) { return $true }
        Start-Sleep -Milliseconds 250
    }
    $false
}

# Blocks the given server ports on nuck10, both ways (block rules win over allow rules), and
# schedules their removal on nuck10 itself after $WatchdogSeconds in case this script never
# returns. Returns the UTC time on the laptop when the rules were in place.
function Block-ServerPorts {
    param([int[]]$Tcp = @(), [int[]]$Udp = @(), [Parameter(Mandatory)][int]$WatchdogSeconds)
    $rules = @()
    foreach ($direction in 'Inbound', 'Outbound') {
        $short = if ($direction -eq 'Inbound') { 'In' } else { 'Out' }
        if ($Tcp) { $rules += "New-NetFirewallRule -Name 'rmstsc-handcheck-cut-$short-TCP' -DisplayName 'rmstsc-handcheck-cut-$short-TCP' -Group '$CutGroup' -Direction $direction -Action Block -Protocol TCP -LocalPort $($Tcp -join ',') | Out-Null" }
        if ($Udp) { $rules += "New-NetFirewallRule -Name 'rmstsc-handcheck-cut-$short-UDP' -DisplayName 'rmstsc-handcheck-cut-$short-UDP' -Group '$CutGroup' -Direction $direction -Action Block -Protocol UDP -LocalPort $($Udp -join ',') | Out-Null" }
    }
    $remove = "Remove-NetFirewallRule -Group '$CutGroup' -ErrorAction SilentlyContinue; Unregister-ScheduledTask -TaskName '$UnblockTask' -Confirm:`$false -ErrorAction SilentlyContinue"
    $argument = ConvertTo-PsLiteral "-NoProfile -NonInteractive -Command `"$remove`""
    Invoke-Nuck10 @"
if (Get-NetFirewallRule -Group '$CutGroup' -ErrorAction SilentlyContinue) { throw 'block rules of an earlier run are still there: run unblock.ps1' }
`$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $argument
`$trigger = New-ScheduledTaskTrigger -Once -At (Get-Date).AddSeconds($WatchdogSeconds)
`$principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
Register-ScheduledTask -TaskName '$UnblockTask' -Action `$action -Trigger `$trigger -Principal `$principal -Force | Out-Null
$($rules -join "`n")
"@ | Out-Null
    [DateTime]::UtcNow
}

# Removes the block rules and the watchdog task. Returns the UTC time on the laptop afterwards.
function Unblock-ServerPorts {
    Invoke-Nuck10 -AllowFailure "Remove-NetFirewallRule -Group '$CutGroup' -ErrorAction SilentlyContinue; Unregister-ScheduledTask -TaskName '$UnblockTask' -Confirm:`$false -ErrorAction SilentlyContinue" | Out-Null
    [DateTime]::UtcNow
}

# The length of a file on nuck10 (0 if absent), to read only what a run appends.
function Get-Nuck10FileLength([string]$Path) {
    $p = ConvertTo-PsLiteral $Path
    [long](Invoke-Nuck10 "if (Test-Path -LiteralPath $p) { (Get-Item -LiteralPath $p).Length } else { 0 }" | Select-Object -Last 1)
}

# What was appended to a file on nuck10 since $Offset (read while the server keeps it open).
function Read-Nuck10FileFrom([string]$Path, [long]$Offset) {
    $p = ConvertTo-PsLiteral $Path
    Invoke-Nuck10 -AllowFailure @"
if (-not (Test-Path -LiteralPath $p)) { return }
`$f = [System.IO.File]::Open($p, 'Open', 'Read', 'ReadWrite')
try {
    if (`$f.Length -lt $Offset) { `$f.Position = 0 } else { `$f.Position = $Offset }
    (New-Object System.IO.StreamReader(`$f)).ReadToEnd()
} finally { `$f.Dispose() }
"@
}

# Windows' own log of session logons and reconnections since $Since (local time on nuck10).
function Get-SessionEvents([DateTime]$SinceUtc) {
    $ticks = $SinceUtc.Ticks
    Invoke-Nuck10 -AllowFailure @"
`$since = [DateTime]::new([long]$ticks, [DateTimeKind]::Utc).ToLocalTime()
Get-WinEvent -FilterHashtable @{ LogName = 'Microsoft-Windows-TerminalServices-LocalSessionManager/Operational'; StartTime = `$since } -ErrorAction SilentlyContinue |
    Sort-Object TimeCreated | ForEach-Object { '{0:HH:mm:ss.fff} id={1} {2}' -f `$_.TimeCreated, `$_.Id, ((`$_.Message -split "``n")[0].Trim()) }
"@
}

# The median of a list of numbers ('' for none).
function Get-Median([double[]]$Values) {
    if (-not $Values -or $Values.Count -eq 0) { return '' }
    $sorted = $Values | Sort-Object
    $n = $sorted.Count
    if ($n % 2 -eq 1) { [double]$sorted[($n - 1) / 2] } else { ([double]$sorted[$n / 2 - 1] + [double]$sorted[$n / 2]) / 2 }
}

# Seconds between two UTC times, one decimal ('-' when either is missing).
function Format-Seconds($From, $To) {
    if ($null -eq $From -or $null -eq $To) { return '-' }
    '{0:N1} s' -f ($To - $From).TotalSeconds
}
