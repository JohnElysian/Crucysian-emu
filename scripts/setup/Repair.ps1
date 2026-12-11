# The repairs behind ClientSETUP's "Fix it for me" that Windows may ask about:
#
#   Repair.ps1 -Firewall -Program <exe>   lets the program out through Windows Firewall
#   Repair.ps1 -Network                   gets this PC back on its network
#   Repair.ps1 -Ports                     takes EVE's two ports back from Windows
#
# Each looks first, changes only what is wrong, and prints one line of JSON: its state is
# ok (nothing was wrong), fixed, denied (Windows asked, and the answer was no) or failed.
param(
    [switch]$Firewall,
    [string]$Program,
    [switch]$Network,
    [switch]$Ports,
    [switch]$Elevated
)
$ErrorActionPreference = 'Stop'

function Write-State([string]$State, [hashtable]$More = @{}) {
    $line = @{ type = 'result'; state = $State } + $More
    [Console]::Out.WriteLine(($line | ConvertTo-Json -Compress))
    exit 0
}
# Runs this script again as Windows' administrator. False when the person said no.
function Invoke-Elevated([string]$Arguments) {
    try {
        $all = '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "{0}" {1} -Elevated' -f $PSCommandPath, $Arguments
        $process = Start-Process -FilePath "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -ArgumentList $all -Verb RunAs -WindowStyle Hidden -PassThru
        $process.WaitForExit()
        $true
    } catch { $false }
}

# ---------------------------------------------------------------- Windows Firewall
# Windows lets every program out unless something has told it not to.
$RuleName = 'Crucysian'
$Outbound = 2
$Block = 0
$Allow = 1
$EveryProfile = 0x7fffffff
function Get-ProgramRules($Policy) {
    @($Policy.Rules | Where-Object {
        $_.Enabled -and $_.Direction -eq $Outbound -and $_.ApplicationName -and
            [Environment]::ExpandEnvironmentVariables($_.ApplicationName) -eq $Program
    })
}
function Test-LetOut {
    $policy = New-Object -ComObject HNetCfg.FwPolicy2
    $rules = Get-ProgramRules $policy
    if (@($rules | Where-Object { $_.Action -eq $Block }).Count -gt 0) { return $false }
    $shut = foreach ($profile in 1, 2, 4) {
        if (($policy.CurrentProfileTypes -band $profile) -and $policy.FirewallEnabled($profile) -and $policy.DefaultOutboundAction($profile) -eq $Block) { $true }
    }
    -not $shut -or @($rules | Where-Object { $_.Action -eq $Allow -and $_.Profiles -eq $EveryProfile }).Count -gt 0
}
# Antivirus programs that bring a firewall of their own, which only they can open.
function Get-OtherFirewalls {
    $on = 0x1000
    try { @(Get-CimInstance -Namespace root/SecurityCenter2 -ClassName FirewallProduct -ErrorAction Stop | Where-Object { $_.productState -band $on } | ForEach-Object { $_.displayName }) } catch { @() }
}
if ($Firewall) {
    if (-not $Program) { exit 2 }
    if ($Elevated) {
        $policy = New-Object -ComObject HNetCfg.FwPolicy2
        foreach ($rule in Get-ProgramRules $policy) { if ($rule.Action -eq $Block) { $rule.Enabled = $false } }
        if (-not (Test-LetOut)) {
            $new = New-Object -ComObject HNetCfg.FWRule
            $new.Name = $RuleName
            $new.Description = 'Lets Crucysian reach the server on this network.'
            $new.ApplicationName = $Program
            $new.RemoteAddresses = 'LocalSubnet'
            $new.Direction = $Outbound
            $new.Profiles = $EveryProfile
            $new.Action = $Allow
            $new.Enabled = $true
            $policy.Rules.Add($new)
        }
        exit 0
    }
    $others = @{ others = @(Get-OtherFirewalls) }
    if (Test-LetOut) { Write-State 'ok' $others }
    $asked = Invoke-Elevated ('-Firewall -Program "{0}"' -f $Program)
    if (Test-LetOut) { Write-State 'fixed' $others }
    Write-State $(if ($asked) { 'failed' } else { 'denied' }) $others
}

# ---------------------------------------------------------------- this PC's network
# Real network cards, wired or Wi-Fi; a Bluetooth one is not a way to a server.
function Get-Cards { @(Get-NetAdapter -Physical -ErrorAction SilentlyContinue | Where-Object { $_.PnPDeviceID -notlike 'BTH*' }) }
function Test-OnNetwork {
    $cards = @(Get-Cards | Where-Object { $_.Status -eq 'Up' } | ForEach-Object { $_.ifIndex })
    @(Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object { $_.InterfaceIndex -in $cards -and $_.IPAddress -notlike '169.254.*' -and $_.AddressState -eq 'Preferred' }).Count -gt 0
}
if ($Network) {
    if ($Elevated) {
        # What every network needs, then what Wi-Fi needs.
        foreach ($name in 'nsi', 'Dhcp', 'NlaSvc', 'WlanSvc') {
            $service = Get-Service -Name $name -ErrorAction SilentlyContinue
            if ($service -and $service.Status -ne 'Running') {
                try { Set-Service -Name $name -StartupType Automatic; Start-Service -Name $name } catch { }
            }
        }
        $cards = Get-Cards
        # Turned off, they are turned on; on already, they start afresh.
        foreach ($card in $cards) {
            try { if ($card.Status -eq 'Disabled') { $card | Enable-NetAdapter -Confirm:$false } else { $card | Restart-NetAdapter -Confirm:$false } } catch { }
        }
        exit 0
    }
    # Wi-Fi that is merely not connected goes back to the network it knows best.
    $wifi = @(Get-Cards | Where-Object { $_.PhysicalMediaType -like '*802.11*' -and $_.Status -eq 'Disconnected' })
    if ($wifi.Count -and -not (Test-OnNetwork)) {
        $known = @(& "$env:SystemRoot\System32\netsh.exe" wlan show profiles | ForEach-Object { if ($_ -match '^\s{4}\S.*?\s:\s(.+)$') { $Matches[1].Trim() } })
        foreach ($name in $known | Select-Object -First 3) {
            [void](& "$env:SystemRoot\System32\netsh.exe" wlan connect "name=$name")
            for ($i = 0; $i -lt 16 -and -not (Test-OnNetwork); $i++) { Start-Sleep -Milliseconds 500 }
            if (Test-OnNetwork) { Write-State 'fixed' }
        }
    }
    if (-not (Invoke-Elevated '-Network')) { Write-State 'denied' }
    # A card that has just started afresh takes a moment to join its network.
    for ($i = 0; $i -lt 50; $i++) {
        if (Test-OnNetwork) { Write-State 'fixed' }
        Start-Sleep -Milliseconds 500
    }
    Write-State 'failed'
}

# ---------------------------------------------------------------- EVE's ports
# Windows can set aside whole runs of ports for its own virtual machines. Asking for these
# two by name keeps them out of that (crucysian-client's LINK_GAME_PORT and the next).
$FirstPort = 26100
$PortCount = 2
function Test-Ports {
    foreach ($port in $FirstPort..($FirstPort + $PortCount - 1)) {
        try {
            $listener = New-Object Net.Sockets.TcpListener ([Net.IPAddress]::Loopback), $port
            $listener.Start(); $listener.Stop()
        } catch { return $false }
    }
    $true
}
if ($Ports) {
    if ($Elevated) {
        $netsh = "$env:SystemRoot\System32\netsh.exe"; $net = "$env:SystemRoot\System32\net.exe"
        [void](& $net stop winnat 2>$null)
        [void](& $netsh int ipv4 add excludedportrange protocol=tcp "startport=$FirstPort" "numberofports=$PortCount" store=persistent)
        [void](& $net start winnat 2>$null)
        exit 0
    }
    if (Test-Ports) { Write-State 'ok' }
    $asked = Invoke-Elevated '-Ports'
    if (Test-Ports) { Write-State 'fixed' }
    Write-State $(if ($asked) { 'failed' } else { 'denied' })
}
exit 2
