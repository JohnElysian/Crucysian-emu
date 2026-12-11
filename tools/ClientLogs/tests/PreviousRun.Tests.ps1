$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Web.Extensions
$source = Get-Content -LiteralPath (Join-Path $PSScriptRoot '../ViewerCore.cs') -Raw
$start = $source.IndexOf('public static class ClientLogPreviousRun {')
$end = $source.IndexOf('// Owns only the controller', $start)
if ($start -lt 0 -or $end -le $start) { throw 'Previous-run component boundaries changed' }
$component = 'using System; using System.Collections.Generic; using System.Diagnostics; using System.IO; using System.Text; using System.Web.Script.Serialization;' + $source.Substring($start, $end - $start)
Add-Type -TypeDefinition $component -ReferencedAssemblies @('System.dll', 'System.Core.dll', 'System.Web.Extensions.dll')
$project = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
$fixtureRoot = Join-Path $project ('_local/clientlogs-recovery-fixtures/' + [Guid]::NewGuid().ToString('N'))
if (-not $fixtureRoot.StartsWith($project + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) { throw 'Fixture escaped project' }
[IO.Directory]::CreateDirectory($fixtureRoot) | Out-Null
$profile = 'owned-recovery-fixture'

function New-Case([string]$name) {
    $directory = Join-Path $fixtureRoot $name
    [IO.Directory]::CreateDirectory($directory) | Out-Null
    return $directory
}
function Write-Terminal([string]$directory, [string]$fault) {
    $result = @{schema=1;client_result=$null;client_error='owned fixture pre-launch rejection';acl_recovery=@{mode='restored';conflicts=@()};acl_recovery_error=$null;collector_cleanup_error=$null}
    $supervisor = @{schema=1;timed_out=$false;client_identity_captured=$false;collector_identity_captured=$false;acl_recovery_verified=$true;failure=''}
    switch ($fault) {
        'conflict' { $result.acl_recovery.conflicts = @('fixture-object') }
        'captured' { $supervisor.client_identity_captured = $true }
        'timeout' { $supervisor.timed_out = $true }
        'cleanup' { $result.collector_cleanup_error = 'fixture cleanup rejected' }
        'child' { $result.client_result = @{collector_drained=$true} }
    }
    [IO.File]::WriteAllText((Join-Path $directory 'direct-run-result.json'), ($result | ConvertTo-Json -Depth 5), [Text.UTF8Encoding]::new($false))
    if ($fault -ne 'missing') {
        [IO.File]::WriteAllText((Join-Path $directory 'direct-supervisor-result.json'), ($supervisor | ConvertTo-Json -Depth 5), [Text.UTF8Encoding]::new($false))
    }
}
function Assert-Refused([string]$directory) {
    $before = @(Get-ChildItem -LiteralPath $directory -File | ForEach-Object { (Get-FileHash -LiteralPath $_.FullName).Hash })
    $refused = $false
    try { [ClientLogPreviousRun]::Archive($directory, $profile) } catch { $refused = $true }
    if (-not $refused) { throw 'Unsafe previous-run state was accepted' }
    $after = @(Get-ChildItem -LiteralPath $directory -File | ForEach-Object { (Get-FileHash -LiteralPath $_.FullName).Hash })
    if (($before -join ',') -ne ($after -join ',') -or (Test-Path -LiteralPath (Join-Path $directory 'run-history'))) { throw 'Rejected receipts were changed' }
}

$valid = New-Case 'verified-prelaunch'
Write-Terminal $valid ''
$expected = @(Get-ChildItem -LiteralPath $valid -File | ForEach-Object { (Get-FileHash -LiteralPath $_.FullName).Hash } | Sort-Object)
[ClientLogPreviousRun]::Archive($valid, $profile)
$archives = @(Get-ChildItem -LiteralPath (Join-Path $valid 'run-history') -Directory)
if ($archives.Count -ne 1 -or @(Get-ChildItem -LiteralPath $valid -File).Count -ne 0) { throw 'Terminal receipts were not retired once' }
$actual = @(Get-ChildItem -LiteralPath $archives[0].FullName -File | ForEach-Object { (Get-FileHash -LiteralPath $_.FullName).Hash } | Sort-Object)
if (($actual -join ',') -ne ($expected -join ',')) { throw 'Archived receipt bytes changed' }
[ClientLogPreviousRun]::Archive($valid, $profile)
if (@(Get-ChildItem -LiteralPath (Join-Path $valid 'run-history') -Directory).Count -ne 1) { throw 'Empty stage created another archive' }
foreach ($fault in @('missing', 'conflict', 'captured', 'timeout', 'cleanup', 'child')) {
    $directory = New-Case $fault
    Write-Terminal $directory $fault
    Assert-Refused $directory
}

function Write-TwoClient([string]$directory, [string]$fault) {
    $first = @{schema=1;state='client_suspended';profile=$profile;client_count=2;pid=1999999999;created_filetime='1'}
    $second = @{schema=1;state='client_suspended';profile=$profile;client_count=2;pid=1999999998;created_filetime='1'}
    $collector = @{schema=1;state='collector_suspended';pid=1999999997;created_filetime='1'}
    $result = @{schema=1;client_result=@{client_count=2;client_exit_success=$false;collector_drained=$true;live_complete=$true};client_error=$null;acl_recovery=@{mode='restored';conflicts=@()};acl_recovery_error=$null;collector_cleanup_error=$null}
    $supervisor = @{schema=1;timed_out=$true;client_identity_captured=$true;second_client_identity_captured=$true;collector_identity_captured=$true;acl_recovery_verified=$true;failure=''}
    switch ($fault) {
        'live-second' { $second.pid = $PID; $second.created_filetime = [string][Diagnostics.Process]::GetCurrentProcess().StartTime.ToUniversalTime().ToFileTimeUtc() }
        'missing-second' { $supervisor.second_client_identity_captured = $false }
        'duplicate' { $second.pid = $first.pid }
        'acl-error' { $result.acl_recovery_error = 'fixture recovery failed' }
        'collector-error' { $result.collector_cleanup_error = 'fixture cleanup failed' }
        'incomplete-relay' { $result.client_result.live_complete = $false }
        'undrained' { $result.client_result.collector_drained = $false }
        'supervisor-failure' { $supervisor.failure = 'fixture recovery failed' }
    }
    foreach ($entry in @(
        @('direct-run-control.json', $first),
        @('direct-run-control-2.json', $second),
        @('direct-collector-control.json', $collector),
        @('direct-run-result.json', $result),
        @('direct-supervisor-result.json', $supervisor)
    )) {
        [IO.File]::WriteAllText((Join-Path $directory $entry[0]), ($entry[1] | ConvertTo-Json -Depth 5), [Text.UTF8Encoding]::new($false))
    }
}

$validPair = New-Case 'two-client-timeout-cleanup'
Write-TwoClient $validPair ''
$expectedPair = @(Get-ChildItem -LiteralPath $validPair -File | ForEach-Object { (Get-FileHash -LiteralPath $_.FullName).Hash } | Sort-Object)
[ClientLogPreviousRun]::Archive($validPair, $profile)
$pairArchives = @(Get-ChildItem -LiteralPath (Join-Path $validPair 'run-history') -Directory)
if ($pairArchives.Count -ne 1) { throw 'Recovered two-client receipts were not archived' }
$actualPair = @(Get-ChildItem -LiteralPath $pairArchives[0].FullName -File | ForEach-Object { (Get-FileHash -LiteralPath $_.FullName).Hash } | Sort-Object)
if (($actualPair -join ',') -ne ($expectedPair -join ',')) { throw 'Two-client receipt bytes changed' }
foreach ($fault in @('live-second', 'missing-second', 'duplicate', 'acl-error', 'collector-error', 'incomplete-relay', 'undrained', 'supervisor-failure')) {
    $directory = New-Case ('two-' + $fault)
    Write-TwoClient $directory $fault
    Assert-Refused $directory
}
Write-Output 'Previous-run recovery: timed-out clients with complete cleanup accepted; unsafe receipts refused and original bytes preserved.'
