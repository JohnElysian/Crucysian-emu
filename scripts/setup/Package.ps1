# Makes the ClientSETUP folder: everything another PC needs to join this server. Setup
# runs it when LAN is on.
#
#   Package.ps1 -Program <crucysian-client.exe> -To <folder>
param(
    [Parameter(Mandatory)][string]$Program,
    [Parameter(Mandatory)][string]$To
)
$ErrorActionPreference = 'Stop'
$scripts = Split-Path -Parent $PSScriptRoot
$parts = [ordered]@{ 'ClientSETUP.bat' = Join-Path $PSScriptRoot 'ClientSETUP.bat'; 'Crucysian\crucysian-client.exe' = $Program }
foreach ($name in 'ClientSetup.ps1', 'Repair.ps1', 'Work.ps1', 'Gate.ps1', 'Native.ps1', 'SetupNative.cs', 'Setup.xaml', 'client-360229.json') {
    $parts["Crucysian\setup\$name"] = Join-Path $PSScriptRoot $name
}
foreach ($name in 'jump-gate.png', 'gate-core.png') { $parts["Crucysian\setup\assets\$name"] = Join-Path $scripts "assets\$name" }
foreach ($part in $parts.GetEnumerator()) {
    $target = Join-Path $To $part.Key
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $target))
    [IO.File]::Copy($part.Value, $target, $true)
}
