# Removes what cut.ps1 and connect-times.ps1 put on nuck10 for a cut, if a run was interrupted
# before it could: the block rules of group rmstsc-handcheck-cut and the task
# rmstsc-handcheck-unblock. Safe to run any time.
#
# Changes on nuck10: removes only those rules and that task. Undo: nothing to undo.

. (Join-Path $PSScriptRoot 'common.ps1')
$null = Unblock-ServerPorts
Invoke-Nuck10 @"
`$left = @(Get-NetFirewallRule -Group '$CutGroup' -ErrorAction SilentlyContinue)
if (`$left.Count -eq 0) { 'no block rules left' } else { 'still there: ' + ((`$left | ForEach-Object Name) -join ', ') }
"@
