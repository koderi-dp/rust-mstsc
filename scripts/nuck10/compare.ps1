# Compares two snapshots made by snapshot.ps1 and prints, per comparison, SAME or the lines that
# differ (< only before, > only after). Files named info-* are shown but not counted.
# Exit code 0 when every counted comparison is the same, 1 otherwise.
#
# Changes on nuck10: nothing (reads files on the laptop only).
#
#   .\compare.ps1 -Before before-service -After after-service

param(
    [Parameter(Mandatory)][string]$Before,
    [Parameter(Mandatory)][string]$After,
    [int]$MaxLines = 25
)
. (Join-Path $PSScriptRoot 'common.ps1')

function Resolve-Snapshot([string]$NameOrPath) {
    $path = if (Test-Path -LiteralPath $NameOrPath) { $NameOrPath } else { Join-Path $RepoRoot "target\nuck10-snapshots\$NameOrPath" }
    if (-not (Test-Path -LiteralPath $path)) { throw "no snapshot '$NameOrPath' ($path)" }
    (Resolve-Path -LiteralPath $path).Path
}

$beforeDir = Resolve-Snapshot $Before
$afterDir = Resolve-Snapshot $After
$names = @(Get-ChildItem -LiteralPath $beforeDir, $afterDir -Filter '*.txt' | Where-Object Name -ne 'taken.txt' | Select-Object -ExpandProperty Name | Sort-Object -Unique)

$counted = 0
$same = 0
foreach ($name in $names) {
    $info = $name -like 'info-*'
    $a = Join-Path $beforeDir $name
    $b = Join-Path $afterDir $name
    if (-not $info) { $counted++ }
    if (-not (Test-Path -LiteralPath $a) -or -not (Test-Path -LiteralPath $b)) {
        '{0,-32} MISSING in {1}' -f $name, $(if (Test-Path -LiteralPath $a) { 'after' } else { 'before' })
        continue
    }
    $left = @(Get-Content -LiteralPath $a)
    $right = @(Get-Content -LiteralPath $b)
    $diff = @(Compare-Object -ReferenceObject $left -DifferenceObject $right -SyncWindow ([Math]::Max($left.Count, $right.Count)) -CaseSensitive)
    if ($diff.Count -eq 0) {
        if (-not $info) { $same++ }
        '{0,-32} SAME{1}' -f $name, $(if ($info) { ' (informational)' } else { '' })
        continue
    }
    '{0,-32} DIFFERENT, {1} lines{2}' -f $name, $diff.Count, $(if ($info) { ' (informational)' } else { '' })
    $diff | Select-Object -First $MaxLines | ForEach-Object {
        $side = if ($_.SideIndicator -eq '<=') { '<' } else { '>' }
        $text = [string]$_.InputObject
        if ($text.Length -gt 160) { $text = $text.Substring(0, 160) + '...' }
        "    $side $text"
    }
    if ($diff.Count -gt $MaxLines) { "    ... $($diff.Count - $MaxLines) more" }
}
''
"$same of $counted comparisons the same ($Before -> $After)"
if ($same -ne $counted) { exit 1 }
