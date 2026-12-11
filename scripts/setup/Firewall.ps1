# Lets other PCs on this network reach the server's LAN port through Windows Firewall.
# Setup runs it when LAN is turned on. Windows asks for approval once; when the rules are
# already there it changes nothing and asks nothing.
#
# The rules open one port to this network only (LocalSubnet). Nothing on the internet
# can use them, whatever a router forwards.
param(
    [Parameter(Mandatory)][string]$Server,
    [switch]$Elevated
)
$ErrorActionPreference = 'Stop'
$Port = '26002'
$Rules = @(@{ Name = 'Crucysian LAN (TCP)'; Protocol = 6 }, @{ Name = 'Crucysian LAN (UDP)'; Protocol = 17 })
$InboundDirection = 1
$Block = 0
$Allow = 1
$EveryProfile = 0x7fffffff

function Test-Rule($Policy, $Rule) {
    try { $found = $Policy.Rules.Item($Rule.Name) } catch { return $false }
    $found.Enabled -and $found.Action -eq $Allow -and $found.Direction -eq $InboundDirection -and
        $found.Protocol -eq $Rule.Protocol -and $found.LocalPorts -eq $Port -and
        $found.RemoteAddresses -eq 'LocalSubnet' -and $found.Profiles -eq $EveryProfile
}
# Windows adds a blocking rule for a program when someone closes its "allow access?"
# question, and a blocking rule beats ours.
function Get-ServerBlocks($Policy) {
    @($Policy.Rules | Where-Object {
        $_.Action -eq $Block -and $_.Direction -eq $InboundDirection -and $_.ApplicationName -and
            [Environment]::ExpandEnvironmentVariables($_.ApplicationName) -eq $Server
    })
}
function Test-Open {
    $policy = New-Object -ComObject HNetCfg.FwPolicy2
    foreach ($rule in $Rules) { if (-not (Test-Rule $policy $rule)) { return $false } }
    (Get-ServerBlocks $policy).Count -eq 0
}

if ($Elevated) {
    $policy = New-Object -ComObject HNetCfg.FwPolicy2
    # Rules are removed by name, and Windows gives both of a pair the same one.
    foreach ($blocked in Get-ServerBlocks $policy) { $policy.Rules.Remove($blocked.Name) }
    foreach ($rule in $Rules) {
        if (Test-Rule $policy $rule) { continue }
        $policy.Rules.Remove($rule.Name)
        $new = New-Object -ComObject HNetCfg.FWRule
        $new.Name = $rule.Name
        $new.Description = 'Lets other PCs on this network play on this Crucysian server.'
        $new.Protocol = $rule.Protocol
        $new.LocalPorts = $Port
        $new.RemoteAddresses = 'LocalSubnet'
        $new.Direction = $InboundDirection
        $new.Profiles = $EveryProfile
        $new.Action = $Allow
        $new.Enabled = $true
        $policy.Rules.Add($new)
    }
    exit 0
}

if (Test-Open) { exit 0 }
try {
    $arguments = '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "{0}" -Server "{1}" -Elevated' -f $PSCommandPath, $Server
    $process = Start-Process -FilePath "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -ArgumentList $arguments -Verb RunAs -WindowStyle Hidden -PassThru
    $process.WaitForExit()
} catch { }
if (Test-Open) { exit 0 }
[Console]::Error.WriteLine('Error: Windows needs your OK to let other PCs in. Choose Yes when it asks.')
exit 1
