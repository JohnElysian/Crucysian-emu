# ClientSETUP: sets a PC up to play on a Crucysian server on the same network. It finds
# the running server by itself (there is no address to type), gets the EVE client,
# connects it, and leaves Play.bat and a desktop shortcut. Without a running server it
# goes no further: it finds out what is wrong, repairs what it can, and waits for it.
#
#   ClientSETUP.bat                normal use
#   -Problem <name>                opened by Play when EVE could not start (play.rs)
#   ClientSETUP.bat -Dev           also shows details on problems
#   -Dev -Rehearse -InstallTo <folder>  the whole flow without a window
#                                  (-ClientPath uses that client instead of downloading;
#                                  -Problem <name> rehearses putting that right instead)
#   -Dev -RenderTo <folder>        draws every screen offscreen to PNG files
#
# The folder it runs from is either the ClientSETUP folder Setup made, or a finished
# install, which holds the same files:
#
#   ClientSETUP.bat    Play.bat    Client\
#   Crucysian\         crucysian-client.exe, setup\ (this script), and what it remembers
param(
    [string]$Problem,
    [switch]$Dev,
    [switch]$Rehearse,
    [string]$InstallTo,
    [string]$ClientPath,
    [string]$RenderTo
)
$ErrorActionPreference = 'Stop'
if (($Rehearse -or $RenderTo -or $InstallTo -or $ClientPath) -and -not $Dev) { exit 2 }
$source = Split-Path -Parent $PSScriptRoot      # the Crucysian folder
$root = Split-Path -Parent $source              # the folder with ClientSETUP.bat
$headless = [bool]$Rehearse
$WindowTitle = 'Crucysian'

# The log and the compiled helpers go beside the rest, or to Windows' temporary folder
# when this runs from somewhere that cannot be written to.
function Test-Writable([string]$Folder) {
    try {
        $probe = Join-Path $Folder "write-check-$PID.tmp"
        [IO.File]::WriteAllText($probe, 'ok'); [IO.File]::Delete($probe)
        $true
    } catch { $false }
}
$installable = Test-Path -LiteralPath (Join-Path $source 'crucysian-client.exe')
$notes = if ($installable -and (Test-Writable $source)) { $source } else { Join-Path $env:TEMP 'Crucysian' }
[void][IO.Directory]::CreateDirectory($notes)

. (Join-Path $PSScriptRoot 'Native.ps1')
Use-ModernTls
Import-SetupNative -Cache (Join-Path $notes 'cache')
if (-not $headless) { [void][Crucysian.Setup.Native]::UsePerMonitorDpi() }
. (Join-Path $PSScriptRoot 'Work.ps1')
. (Join-Path $PSScriptRoot 'Gate.ps1')

# ---------------------------------------------------------------- places
$P = @{
    Log      = Join-Path $notes 'setup.log'
    Manifest = Join-Path $PSScriptRoot 'client-360229.json'
    Assets   = Join-Path $PSScriptRoot 'assets'
}
if (-not (Test-Path -LiteralPath $P.Assets)) { $P.Assets = Join-Path $source 'assets' }
# Everything goes into one folder: the client, and Crucysian's own files beside it.
function Set-Place([string]$Folder) {
    $P.Folder = $Folder
    $P.Home = Join-Path $Folder 'Crucysian'
    $P.Program = Join-Path $P.Home 'crucysian-client.exe'
    $P.Downloads = Join-Path $P.Home 'downloads'
    $P.SevenZip = Join-Path $P.Home '7zip\7zr.exe'
    $P.Client = Join-Path $Folder 'Client'
    $P.ClientPartial = Join-Path $Folder 'Client.partial'
    $P.Play = Join-Path $Folder 'Play.bat'
}
$Steps = 0          # this setup shows no step dots
$StepList = @()
# Where the client's longest path still fits in what Windows allows.
$LongestFolder = 100

# ---------------------------------------------------------------- every word the user sees
$T = $SharedWords + @{
    welcome   = @{ Title = 'Welcome to Crucible'; Line = "Let${Q}s find your server and get you flying."; Primary = 'Find my server' }
    search    = @{ Title = 'Looking for your server'; Line = 'Searching your network' }
    found     = @{ Title = 'We found {0}'; Primary = 'Join'; Secondary = 'Show the next one' }
    nobody    = 'Your universe is waiting.'
    onepilot  = 'One pilot is flying right now.'
    pilots    = '{0} pilots are flying right now.'
    here      = "It${Q}s on this PC."
    several   = 'Server {0} of {1}'
    notfound  = @{ Title = "We can${Q}t find your server"; Line = "Check that it${Q}s running on its PC, with LAN on."; Primary = 'Fix it for me'; Secondary = 'Look again' }
    blocked   = @{ Title = "Something${Q}s in the way"; Line = "{0} is there, but this PC can${Q}t connect to it."; Primary = 'Fix it for me'; Secondary = 'Try again' }
    refused   = @{ Title = "{0} said no"; Line = 'It only lets in PCs on its own home network.'; Primary = 'Fix it for me'; Secondary = 'Try again' }
    impostor  = @{ Title = "That${Q}s not your server"; Line = "Something on this network is pretending to be it."; Primary = 'Look again' }
    changed   = @{ Title = "That${Q}s a different server"; Line = "There${Q}s a server here, but not the one you joined."; Primary = 'Join this one'; Secondary = 'Look again' }
    version   = @{ Title = 'Time to update'; Line = "Copy the ClientSETUP folder from your server${Q}s PC again, then open it."; Primary = 'Try again' }
    starting  = @{ Title = 'Your server is starting'; Line = "We${Q}ll carry on as soon as it${Q}s ready." }
    full      = @{ Title = 'Your server is full'; Line = 'Try again in a little while.'; Primary = 'Try again' }
    network   = @{ Title = 'No network'; Line = "This PC isn${Q}t connected to your server${Q}s network."; Primary = 'Fix it for me'; Secondary = 'Try again' }
    busy      = @{ Title = "Something${Q}s in the way"; Line = 'Another program is using the connection EVE needs.'; Primary = 'Fix it for me'; Secondary = 'Try again' }
    eve       = @{ Title = "EVE couldn${Q}t start"; Line = "Let${Q}s find out why."; Primary = 'Fix it for me'; Secondary = 'Try again' }
    sac       = @{ Title = 'Windows is blocking new apps'; Line = 'Smart App Control stops this PC running Crucysian. You can turn it off in Windows Security.'; Primary = 'Open Windows Security'; Secondary = 'Try again' }
    haveeve   = @{ Title = 'You already have EVE'; Primary = 'Use this one'; Secondary = 'Download another' }
    place     = @{ Title = 'Where should EVE go?'; Primary = 'Download it here'; Secondary = 'Choose another folder' }
    placefine = "It${Q}s a 5 GB download, and needs {0} GB free. You have {1:N0} GB."
    badplace  = @{ Title = "That folder won${Q}t work"; Primary = 'Choose another folder' }
    cloud     = "EVE can${Q}t run from OneDrive."
    shared    = "Choose a folder on this PC, not on another one."
    toolong   = "That folder${Q}s path is too long for EVE. Choose a shorter one."
    letters   = "EVE can${Q}t read the letters in that folder${Q}s name."
    readonly  = "We${Q}re not allowed to save anything there."
    wrong     = @{ Title = "That${Q}s not Crucible"; Line = "EVE is in that folder, but it${Q}s a different version."; Primary = 'Choose another folder' }
    inuse     = @{ Title = "Let${Q}s leave that one alone"; Line = "That EVE is set up for another server, so we${Q}ll download you a fresh one."; Primary = 'Carry on' }
    moved     = @{ Title = "This folder isn${Q}t ready"; Line = 'Open ClientSETUP from the folder your server made.'; Primary = 'Close' }
    preparing = @{ Title = 'Connecting you to {0}'; Line = 'Almost there.' }
    ready     = @{ Title = "You${Q}re ready to fly"; Line = '{0} is waiting.'; Fine = 'You can also open Crucysian from your desktop.'; Primary = 'Play' }
    allset    = @{ Title = "You${Q}re all set"; Line = '{0} is waiting.'; Primary = 'Play'; Secondary = 'Set up again' }
    fix       = @{ Title = "Let${Q}s fix one thing"; Line = 'Your EVE client needs to be connected again.'; Primary = 'Fix it for me' }
    opening   = @{ Title = 'Opening EVE'; Line = 'Finding {0}' }
    # "Fix it for me", and each thing it looks into.
    repair    = @{
        Title = "Let${Q}s fix this"; Waiting = 'Over to you'; Done = 'All fixed'
        Again = 'Check again'; Close = 'Close'
        Waits = "We${Q}ll carry on by ourselves once it${Q}s done."
        asks  = 'If Windows asks, choose Yes.'
        network = @{
            Name = 'Your connection'
            Now = 'Checking that this PC is on your network'; Ok = 'This PC is on your network.'
            Mend = 'Getting this PC back on your network.'; Fixed = "We got this PC back on your network."
            You = 'Connect this PC to the same Wi-Fi or router as your server.'
            Vpn = '{0} is hiding your network. Turn it off.'
            Button = 'Network settings'
        }
        firewall = @{
            Name = "This PC${Q}s firewall"
            Now = 'Checking that it lets Crucysian through'; Ok = 'It lets Crucysian through.'
            Mend = 'Letting Crucysian through.'; Fixed = 'We let Crucysian through.'
            You = "It won${Q}t let Crucysian through yet. It needs your OK."
            Button = 'Let it through'
        }
        pc = @{
            Name = "Your server${Q}s PC"
            Now = 'Looking for it on your network'; Ok = "{0} is on."
            One = 'We can see one other device on your network.'; Some = 'We can see {0} other devices on your network.'
            Skip = 'Your network is too big to look at every device.'
            Mend = "It${Q}s off or asleep, so we${Q}re waking it up."; Fixed = 'We woke up {0}.'
            You = 'Turn on {0}, and connect it to this network.'
            Alone = "We can${Q}t see any other PC. If this is guest Wi-Fi, use your main Wi-Fi instead."
        }
        server = @{
            Name = 'Your server'
            Now = 'Looking for it'; Ok = 'We found it.'
            You = "On {0}, open Start.bat. If that${Q}s already open, open Setup there, choose Settings and turn on LAN."
            Somewhere = 'the PC that hosts it'
            Starting = "It${Q}s starting up."
            Blocked = "{0} is blocking us. On that PC, open Setup, choose Settings, then Save. That opens its firewall."
            Refused = '{0} is on another network. Connect both PCs to the same router.'
            Others = '{0} has a firewall of its own. Let Crucysian through it.'
        }
        ports = @{
            Name = "EVE${Q}s connection"
            Now = 'Checking that nothing else is using it'; Ok = 'Nothing else is using it.'
            Ours = 'We closed another copy of Crucysian.'
            Mend = 'Taking it back from Windows.'; Fixed = 'We took it back from Windows.'
            You = '{0} is using it. Close that program.'; Restart = 'Restart this PC, then play again.'
        }
        files = @{
            Name = 'Your EVE files'
            Now = 'Checking every file'; Ok = 'Every file is here.'
            Unprepared = "They need connecting again. We${Q}ll do that next."
            One = 'One file is missing or damaged.'; Some = '{0} files are missing or damaged.'
            Button = 'Download EVE again'
        }
        eve = @{
            Name = 'Opening EVE'
            Now = 'Checking what stops it'; Fixed = 'We put its display settings back to how they came.'; Ok = 'Nothing is stopping it.'
        }
    }
}
$T.eveopen = $T.eveopen + @{ Primary = 'Close it for me' }

# ---------------------------------------------------------------- state
$S = New-WorkState
$S.Found = $null         # the last search's result
$S.Shown = 0             # which of the servers found is on screen
$S.Server = $null        # the one being joined
$S.Installed = $null     # what is set up in this folder already
$S.ServerName = 'your server'
$S.Repair = $null        # what Fix it for me is doing
Set-Place $root
if (Test-Path -LiteralPath $P.Log) { Remove-Item -LiteralPath $P.Log -Force -ErrorAction SilentlyContinue }
# Files from a zip or another PC can carry Windows' web mark, which stops at a warning.
if ($installable) { @(Get-ChildItem -LiteralPath $PSScriptRoot -Recurse -File) + @(Get-ChildItem -LiteralPath $source -File) + @(Get-ChildItem -LiteralPath $root -Filter '*.bat' -File) | Unblock-File -ErrorAction SilentlyContinue }

# The helper program: what finds the server, prepares the client and carries EVE.
function Get-HelperProgram { if (Test-Path -LiteralPath $P.Program) { $P.Program } else { Join-Path $source 'crucysian-client.exe' } }
function New-HelperWork([string]$Command, [Crucysian.Setup.ProgressFormat]$Format = 'None') {
    [void][IO.Directory]::CreateDirectory($P.Home)
    New-ProcessWork (Get-HelperProgram) ('--home {0} {1}' -f (Quote $P.Home), $Command) $Format
}

# ---------------------------------------------------------------- finding the server
# The search's own rounds drive the screen: each one that goes out sends a wave from
# the gate.
function Find-Servers([string]$AutoJoin) {
    Stop-AllWork
    $S.AutoJoin = $AutoJoin
    $S.FromPlay = $false
    if (-not (Test-Windows)) { Show-Screen 'oldpc' -Mode 'dim' -Primary { Close-Setup }; Finish-Headless 1; return }
    if (Test-SmartAppControl) { Show-Screen 'sac' -Mode 'dim' -Primary { Start-Process 'windowsdefender://appbrowser' } -Secondary { Find-Servers }; Finish-Headless 1; return }
    Show-Screen 'search' -Mode 'search'
    $S.Round = 0
    $find = New-Task -Step 0 -Name 'find the server' -Start { New-HelperWork 'find' Events } -Progress {
        param($w)
        if ($w.Completed -gt $S.Round) { $S.Round = $w.Completed; Start-Wave }
    } -Finish { param($w) $S.Found = Get-ResultJson $w }
    $status = New-Task -Step 0 -Name 'look for a setup' -Start { New-HelperWork 'status' } -Finish { param($w) $S.Installed = Get-ResultJson $w }
    [void](Start-Lane 'find' @($status, $find) { Show-Found })
}
function Get-OpenServers { @($S.Found.servers | Where-Object { -not $_.problem }) }
function Show-Found {
    if ($null -eq $S.Found) { Show-NotFound; return }
    $open = @(Get-OpenServers)
    if ($open.Count -eq 0) {
        $closed = @($S.Found.servers)
        if ($closed.Count -eq 0) { Show-NotFound; return }
        $S.ServerName = [string]$closed[0].name
        switch ([string]$closed[0].problem) {
            'Version' { Show-Problem 'version' }
            'Starting' { Show-Problem 'starting' }
            'Full' { Show-Problem 'full' }
            'Impostor' { Show-Problem 'impostor' }
            'Blocked' { Show-Problem 'blocked' }
            default { Show-Problem 'refused' }
        }
        return
    }
    $S.Shown = 0
    for ($i = 0; $i -lt $open.Count; $i++) {
        if ($S.AutoJoin -and $open[$i].id -eq $S.AutoJoin) { Join-Server $open[$i]; return }
        if ($S.Installed.installed -and $open[$i].id -eq $S.Installed.server.id) { $S.Shown = $i }
    }
    Show-Server
}
function Show-Server {
    $open = @(Get-OpenServers)
    $server = $open[$S.Shown % $open.Count]
    $line = switch ([int]$server.pilots) { 0 { $T.nobody } 1 { $T.onepilot } default { $T.pilots -f $server.pilots } }
    if ($server.this_pc) { $line = '{0} {1}' -f $T.here, $line }
    $fine = if ($open.Count -gt 1) { $T.several -f ($S.Shown % $open.Count + 1), $open.Count } else { $null }
    $next = if ($open.Count -gt 1) { { $S.Shown++; Show-Server } } else { $null }
    Show-Screen 'found' -Mode 'lit' -Name $server.name -Line $line -Fine $fine -Primary { $open = @(Get-OpenServers); Join-Server $open[$S.Shown % $open.Count] } -Secondary $next
    Start-Signal
}
function Show-NotFound {
    if ($null -ne $S.Found -and -not $S.Found.connected) { Show-Problem 'network' } else { Show-Problem 'server' }
}
function Join-Server($Server) {
    $S.Server = $Server
    $S.ServerName = [string]$Server.name
    Write-SetupLog "joining $($Server.name) ($($Server.id))"
    $client = [string]$S.Installed.client
    if ($S.Installed.installed -and (Test-ClientFolder $client) -eq 'ok') { $S.ClientPath = $client; Start-Prepare; return }
    if ((Test-ClientFolder $P.Client) -eq 'ok') { $S.ClientPath = $P.Client; Start-Prepare; return }
    Find-Client
}

# ---------------------------------------------------------------- the EVE client
# An untouched Crucible client already on this PC can be used as it is. One that is set
# up for another server is never touched.
function Find-Client {
    $folders = New-Object System.Collections.ArrayList
    if ($ClientPath) { [void]$folders.Add($ClientPath) }
    elseif (-not $headless) {
        foreach ($p in @(Get-Process -Name ExeFile -ErrorAction SilentlyContinue)) { try { [void]$folders.Add((Split-Path -Parent (Split-Path -Parent $p.Path))) } catch { } }
        foreach ($base in ${env:ProgramFiles(x86)}, $env:ProgramFiles) { if ($base) { [void]$folders.Add((Join-Path $base 'CCP\EVE')) } }
        [void]$folders.Add((Join-Path $env:USERPROFILE 'EVE'))
        foreach ($drive in [IO.DriveInfo]::GetDrives()) {
            if ($drive.DriveType -ne 'Fixed' -or -not $drive.IsReady) { continue }
            foreach ($name in 'EVE', 'Games\EVE', 'CCP\EVE', 'EVE Online', 'Crucible') { [void]$folders.Add((Join-Path $drive.Name $name)) }
        }
        [void]$folders.Add((Join-Path (Split-Path -Parent $root) 'Client'))
    }
    $S.StockClient = $null
    $tasks = @($folders | Select-Object -Unique | Where-Object { (Test-ClientFolder $_) -eq 'ok' } | Select-Object -First 8 | ForEach-Object {
        New-Task -Step 0 -Name "look at $_" -Data @{ Path = [IO.Path]::GetFullPath($_) } -Start {
            param($d)
            if ($S.StockClient) { return $null }
            New-HelperWork ('check --client ' + (Quote $d.Path))
        } -Finish {
            param($w, $d)
            if ($w -and (Get-ResultJson $w).state -eq 'stock') { $S.StockClient = $d.Path }
        }
    })
    [void](Start-Lane 'client' $tasks {
        if ($S.StockClient) { Show-Screen 'haveeve' -Mode 'dim' -Line $S.StockClient -Primary { Use-Client $S.StockClient } -Secondary { Show-Place } }
        else { Show-Place }
    })
}
# Crucysian's own files go beside a download, or where they already are.
function Use-Client([string]$Path) {
    $S.ClientPath = $Path
    if (-not $S.PlaceChosen) { Set-Place (Get-DefaultPlace) }
    Start-Prepare
}

# ---------------------------------------------------------------- the folder
# Why EVE cannot go in a folder, or nothing.
function Get-PlaceProblem([string]$Folder) {
    if ($Folder.StartsWith('\\')) { return $T.shared }
    $drive = New-Object IO.DriveInfo ([IO.Path]::GetPathRoot($Folder))
    if ($drive.DriveType -notin 'Fixed', 'Removable') { return $T.shared }
    if (Test-Cloud $Folder) { return $T.cloud }
    if ($Folder.Length -gt $LongestFolder) { return $T.toolong }
    if (-not [Crucysian.Setup.Native]::IsAnsi($Folder)) { return $T.letters }
    # The nearest folder that exists says whether a new one can be made in it.
    $existing = $Folder
    while ($existing -and -not (Test-Path -LiteralPath $existing)) { $existing = Split-Path -Parent $existing }
    if (-not $existing) { return $T.readonly }
    try {
        $probe = Join-Path $existing "folder-check-$PID.tmp"
        [void](New-Item -ItemType Directory -Path $probe -ErrorAction Stop)
        [IO.Directory]::Delete($probe)
    } catch { return $T.readonly }
}
# This folder, where it can hold EVE; otherwise one of its own.
function Get-DefaultPlace {
    if ($InstallTo) { return [IO.Path]::GetFullPath($InstallTo) }
    $drive = New-Object IO.DriveInfo ([IO.Path]::GetPathRoot($(if ($root.StartsWith('\\')) { $env:SystemRoot } else { $root })))
    if (-not (Get-PlaceProblem $root) -and $drive.DriveType -eq 'Fixed') { return $root }
    $base = Join-Path $env:USERPROFILE 'Crucysian'
    if (Get-PlaceProblem $base) { $base = Join-Path ([IO.Path]::GetPathRoot($env:SystemRoot)) 'Crucysian' }
    $base
}
function Show-Place([string]$Folder) {
    if (-not $Folder) { $Folder = if (-not $InstallTo -and $S.PlaceChosen) { $P.Folder } else { Get-DefaultPlace } }
    $bad = Get-PlaceProblem $Folder
    if ($bad) { Show-Screen 'badplace' -Mode 'dim' -Line $bad -Primary { Select-Place }; Finish-Headless 1; return }
    Set-Place $Folder
    # Carry on with a client that is already there. One that could not be used is left
    # alone, and the new one goes in a folder of its own.
    if ((Test-ClientFolder $P.Client) -eq 'ok' -and $P.Client -ne $S.BadClient) { $S.ClientPath = $P.Client; Start-Prepare; return }
    for ($n = 2; Test-Path -LiteralPath $P.Client; $n++) { Set-Place (Join-Path $Folder "Crucysian-$n") }
    $Folder = $P.Folder
    $fine = $T.placefine -f ($ClientDownloadFreeBytes / 1GB), [Math]::Floor([Crucysian.Setup.Native]::FreeBytes($Folder) / 1GB)
    Show-Screen 'place' -Mode 'dim' -Line $Folder -Fine $fine -Primary { Start-ClientDownload } -Secondary { Select-Place }
}
function Select-Place {
    $hwnd = (New-Object Windows.Interop.WindowInteropHelper $window).Handle
    $chosen = [Crucysian.Setup.Native]::PickFolder($hwnd, 'Choose a folder for EVE')
    if (-not $chosen) { return }
    # A folder that holds EVE itself.
    if (Test-Path -LiteralPath (Join-Path $chosen 'bin\ExeFile.exe')) {
        if ((Test-ClientFolder $chosen) -ne 'ok') { Show-Screen 'wrong' -Mode 'dim' -Primary { Select-Place }; return }
        $S.ChosenClient = $chosen
        $S.ChosenState = ''
        $look = New-Task -Step 0 -Name 'look at the chosen client' -Start { New-HelperWork ('check --client ' + (Quote $S.ChosenClient)) } -Finish { param($w) $S.ChosenState = [string](Get-ResultJson $w).state }
        [void](Start-Lane 'client' @($look) {
            if ($S.ChosenState -in 'stock', 'ready') { Use-Client $S.ChosenClient }
            else { Show-Screen 'inuse' -Mode 'dim' -Primary { Show-Place } }
        })
        return
    }
    # A folder of other things keeps them: EVE goes in a new folder inside it.
    $ours = foreach ($name in 'ClientSETUP.bat', 'Crucysian\connection.json', 'Crucysian\downloads') { Test-Path -LiteralPath (Join-Path $chosen $name) }
    if ($ours -notcontains $true -and @(Get-ChildItem -LiteralPath $chosen -Force -ErrorAction SilentlyContinue | Select-Object -First 1).Count -gt 0) { $chosen = Join-Path $chosen 'Crucysian' }
    $S.PlaceChosen = $true
    Show-Place $chosen
}
# Puts this setup's own files in the chosen folder, so it can be opened again from there.
function Copy-Setup {
    [void][IO.Directory]::CreateDirectory($P.Home)
    if ([IO.Path]::GetFullPath($P.Home) -eq [IO.Path]::GetFullPath($source)) { return }
    foreach ($file in @(Get-ChildItem -LiteralPath $PSScriptRoot -Recurse -File) + @(Get-Item -LiteralPath (Join-Path $source 'crucysian-client.exe'))) {
        $target = Join-Path $P.Home $file.FullName.Substring($source.Length + 1)
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $target))
        # The helper is in use while EVE is open, and then it is the one to keep.
        try { [IO.File]::Copy($file.FullName, $target, $true) } catch { if (-not (Test-Path -LiteralPath $target)) { throw } }
    }
    $opener = Join-Path $root 'ClientSETUP.bat'
    if (Test-Path -LiteralPath $opener) { [IO.File]::Copy($opener, (Join-Path $P.Folder 'ClientSETUP.bat'), $true) }
}
function Start-ClientDownload {
    Copy-Setup
    $problem = Get-SpaceProblem
    if ($problem) { Show-Screen 'space' -Mode 'dim' -Line $problem -Primary { Show-Place }; Finish-Headless 1; return }
    [Crucysian.Setup.Native]::KeepAwake($true)
    Start-ClientFetch { $S.ClientPath = $P.Client; Start-Prepare }
}

# ---------------------------------------------------------------- connecting
# The timer carries on once EVE has closed.
function Show-EveOpen {
    $S.WaitingForEve = $true
    Show-Screen 'eveopen' -Mode 'dim' -Primary {
        $bin = Join-Path $S.ClientPath 'bin\'
        foreach ($p in @(Get-Process -Name ExeFile -ErrorAction SilentlyContinue)) {
            try { if ($p.Path.StartsWith($bin, [StringComparison]::OrdinalIgnoreCase)) { $p.Kill() } } catch { Write-SetupLog "EVE stayed open: $($_.Exception.Message)" }
        }
    }
}
function Start-Prepare {
    if (Test-EveRunning $S.ClientPath) { Show-EveOpen; return }
    if (-not $S.Server) { Find-Servers; return }
    Copy-Setup
    Show-Screen 'preparing' -Mode 'charging' -Dial 0 -Name $S.ServerName
    $prepare = New-Task -Step 0 -Name 'connect the client' -Start {
        New-HelperWork ('prepare --client {0} --server {1}' -f (Quote $S.ClientPath), $S.Server.id) Events
    } -Progress { param($w) Set-Dial $w.Fraction } -Finish {
        param($w)
        if (-not (Get-ResultJson $w).ready) { throw 'Your EVE client could not be connected.' }
        New-Shortcuts
    }
    [void](Start-Lane 'connect' @($prepare) {
        [Crucysian.Setup.Native]::KeepAwake($false)
        Show-Screen 'ready' -Mode 'open' -Name $S.ServerName -Primary { Start-Play }
        Finish-Headless 0
    })
}
# Play.bat, and the desktop shortcut to it.
function New-Shortcuts {
    $lines = '@echo off',
        'rem Finds your Crucysian server and opens EVE on it.',
        'if not exist "%~dp0Crucysian\crucysian-client.exe" (',
        '  echo Some of Crucysian is missing. Open ClientSETUP.bat.',
        '  pause',
        '  exit /b 1',
        ')',
        'start "" "%~dp0Crucysian\crucysian-client.exe" play', ''
    [IO.File]::WriteAllText($P.Play, ($lines -join "`r`n"), [Text.Encoding]::ASCII)
    if ($Rehearse) { return }
    try {
        $shell = New-Object -ComObject WScript.Shell
        $link = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Desktop')) 'Crucysian.lnk'))
        $link.TargetPath = $P.Play
        $link.WorkingDirectory = $P.Folder
        $link.WindowStyle = 7
        $link.IconLocation = (Join-Path $S.ClientPath 'eve.exe') + ',0'
        $link.Description = 'Play EVE on your Crucysian server'
        $link.Save()
    } catch { Write-SetupLog "no desktop shortcut: $($_.Exception.Message)" }
}

# ---------------------------------------------------------------- play
# The helper finds the server, opens EVE and stays to carry it; this window closes once
# EVE is open.
function Start-Play {
    $S.FromPlay = $true
    Show-Screen 'opening' -Mode 'open' -Name $S.ServerName
    $info = New-Object Diagnostics.ProcessStartInfo $P.Program, ('--home {0} play --quiet' -f (Quote $P.Home))
    $info.UseShellExecute = $false
    $info.WorkingDirectory = $P.Home
    $S.PlayedBefore = @(Get-Process -Name ExeFile -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
    $S.EveOpenedAt = $null
    $S.PlayProcess = [Diagnostics.Process]::Start($info)
}
function Update-Play {
    $play = $S.PlayProcess
    if ($null -eq $play) { return }
    if ($S.EveOpenedAt) {
        if (([DateTime]::UtcNow - $S.EveOpenedAt).TotalSeconds -ge 2) { $S.PlayProcess = $null; Close-Setup }
        return
    }
    $opened = @(Get-Process -Name ExeFile -ErrorAction SilentlyContinue | Where-Object { $_.Id -notin $S.PlayedBefore }).Count -gt 0
    if ($opened) { $S.EveOpenedAt = [DateTime]::UtcNow; return }
    if (-not $play.HasExited) { return }
    $S.PlayProcess = $null
    $name = switch ($play.ExitCode) { 0 { '' } 10 { 'setup' } 11 { 'client' } 12 { 'server' } 13 { 'changed' } 14 { 'version' } 15 { 'starting' } 16 { 'full' } 17 { 'refused' } 18 { 'network' } 19 { 'busy' } default { 'eve' } }
    if ($name) { Write-SetupLog "play ended with code $($play.ExitCode)"; Show-Problem $name } else { Close-Setup }
}

# ---------------------------------------------------------------- when something is wrong
# Tries again whatever could not be done: playing, where this PC is set up, or the search.
function Restart-Setup {
    Stop-AllWork
    $S.WaitingFor = $null
    if ($S.FromPlay) { Start-Play } else { Find-Servers $S.AutoJoin }
}
function Show-Problem([string]$Name) {
    $again = { Restart-Setup }
    $S.Problem = $Name
    $fix = { Start-Repair $S.Problem }
    switch ($Name) {
        'setup' { Show-Screen 'welcome' -Mode 'dormant' -Primary { Find-Servers }; return }
        'client' { Show-Screen 'fix' -Mode 'dim' -Primary $fix }
        'server' { Show-Screen 'notfound' -Mode 'dim' -Primary $fix -Secondary $again }
        { $_ -in 'blocked', 'refused' } { Show-Screen $Name -Mode 'dim' -Name $S.ServerName -Primary $fix -Secondary $again }
        { $_ -in 'network', 'busy', 'eve' } { Show-Screen $Name -Mode 'dim' -Primary $fix -Secondary $again }
        'changed' { Show-Screen 'changed' -Mode 'dim' -Primary { Find-Servers } -Secondary $again }
        'starting' { Show-Screen 'starting' -Mode 'dim'; $S.WaitingFor = [DateTime]::UtcNow.AddSeconds(4) }
        default { Show-Screen $Name -Mode 'dim' -Primary $again }
    }
    Finish-Headless 1
}
function Show-Failure($Task, $Work) {
    Stop-AllWork
    $message = [string]$Work.Error
    $key = Get-DownloadProblem $Work
    if ($key) { Show-Screen $key -Mode 'dim' -Primary { Start-ClientDownload }; Finish-Headless 1; return }
    if ($message -match 'Close this EVE client') { Show-EveOpen; return }
    if ($message -match 'find your server') { $S.AutoJoin = [string]$S.Server.id; Show-Problem 'server'; return }
    if ($message -match 'not a stock|untouched|Select a stock|changed since setup|original Crucible') { $S.BadClient = $S.ClientPath; Show-Screen 'inuse' -Mode 'dim' -Primary { Show-Place }; Finish-Headless 1; return }
    $fine = if ($Dev -and $Work -is [Crucysian.Setup.ProcessWork]) { ($Work.Tail | Select-Object -Last 4) -join "`n" } else { $null }
    Show-Screen 'failed' -Mode 'dim' -Line (Get-PlainSentence $message) -Fine $fine -Primary { Restart-Setup }
    Finish-Headless 1
}

# ---------------------------------------------------------------- putting it right
# "Fix it for me" looks into each thing that can keep this PC from its server, in order.
# What it can repair it repairs; for the rest it says what to do, keeps looking, and
# carries on by itself once that is done. Then it tries again whatever could not be done.
$RepairChecks = @{
    server  = 'network', 'firewall', 'pc', 'server'
    blocked = 'network', 'firewall', 'pc', 'server'
    refused = 'network', 'firewall', 'pc', 'server'
    network = 'network', 'firewall', 'pc', 'server'
    busy    = 'ports', 'server'
    eve     = 'files', 'ports', 'eve'
    client  = , 'files'
}
function Start-Repair([string]$Problem) {
    Stop-AllWork
    $S.WaitingFor = $null
    Write-SetupLog "fixing $Problem"
    Show-Repair $Problem $RepairChecks[$Problem]
    Start-Check
}
function Get-Check { $S.Repair.Checks[$S.Repair.At] }
# A check that is waiting for the player keeps what it said on screen while it looks again.
function Start-Check {
    $key = Get-Check
    if (-not $S.Repair.Waiting) { Set-Check $key 'now' $T.repair[$key].Now }
    & $Checks[$key]
}
# Asks one question beside the window; $Then hears the answer, or nothing.
function Start-Asking([scriptblock]$Ask, [scriptblock]$Then) {
    $S.Repair.Answer = $null
    $S.Repair.Then = $Then
    $task = New-Task -Step 0 -Name "check $(Get-Check)" -Start $Ask -Catch { } -Finish { param($w) if ($S.Repair) { $S.Repair.Answer = Get-ResultJson $w } }
    [void](Start-Lane 'repair' @($task) { if ($S.Repair) { & $S.Repair.Then $S.Repair.Answer } })
}
function New-RepairWork([string]$What) {
    New-ProcessWork "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" ('-NoProfile -ExecutionPolicy Bypass -File {0} {1}' -f (Quote (Join-Path $PSScriptRoot 'Repair.ps1')), $What) None
}
# Each repair is tried once; after that it is the player's turn.
function Test-FirstTry([string]$Repair) {
    if ($S.Repair.Tried -contains $Repair) { return $false }
    $S.Repair.Tried += $Repair
    $true
}
function Show-Mending([string]$Words) { $S.Repair.Waiting = $false; Set-Check (Get-Check) 'now' $Words; Update-RepairTitle }
function Complete-Check([string]$Words) {
    Set-Check (Get-Check) 'ok' $Words
    $fix = $S.Repair
    $fix.Waiting = $false
    $fix.At++
    if ($fix.At -lt $fix.Checks.Count) { Update-RepairTitle; Start-Check; return }
    Update-RepairTitle
    $fix.DoneAt = [DateTime]::UtcNow.AddSeconds(1.2)
}
function Wait-Check([string]$Words, [string]$Button, [scriptblock]$Press) {
    Set-Check (Get-Check) 'you' $Words $Button $Press
    $S.Repair.Waiting = $true
    $S.Repair.AgainAt = [DateTime]::UtcNow.AddSeconds(3)
    Update-RepairTitle
    Finish-Headless 1
}
function Update-Repair {
    $fix = $S.Repair
    if ($null -eq $fix) { return }
    if ($fix.AgainAt -and [DateTime]::UtcNow -ge $fix.AgainAt) { $fix.AgainAt = $null; Start-Check }
    if ($fix.DoneAt -and [DateTime]::UtcNow -ge $fix.DoneAt) {
        $next = if ($fix.Next) { $fix.Next } else { { Restart-Setup } }
        Close-Repair
        & $next
    }
}
# Leaves the checks for a screen that says more.
function Exit-Repair([scriptblock]$Next) { Close-Repair; & $Next }

# ---- the checks, each ending in Complete-Check, Wait-Check, a repair and another look,
# or a screen of its own
$Checks = @{
    network = {
        Start-Asking { New-HelperWork 'doctor network' } {
            param($seen)
            $words = $T.repair.network
            if ($seen.state -eq 'ok') { Complete-Check $(if ($S.Repair.Tried -contains 'network') { $words.Fixed } else { $words.Ok }) }
            elseif ($seen.state -eq 'vpn') { Wait-Check ($words.Vpn -f (@($seen.vpn) -join ', ')) }
            elseif (Test-FirstTry 'network') {
                Show-Mending "$($words.Mend) $($T.repair.asks)"
                Start-Asking { New-RepairWork '-Network' } { Start-Check }
            }
            else { Wait-Check $words.You $words.Button { Start-Process 'ms-settings:network' } }
        }
    }
    firewall = {
        Start-Asking { New-RepairWork ('-Firewall -Program ' + (Quote (Get-HelperProgram))) } {
            param($seen)
            $words = $T.repair.firewall
            $S.Repair.Firewalls = @($seen.others)
            switch ([string]$seen.state) {
                'fixed' { Complete-Check $words.Fixed }
                { $_ -in 'denied', 'failed' } {
                    Wait-Check $words.You $words.Button { $S.Repair.Waiting = $false; Start-Check }
                    $S.Repair.AgainAt = $null      # looking again would have Windows ask again
                }
                default { Complete-Check $words.Ok }
            }
        }
    }
    pc = {
        Start-Asking { New-HelperWork 'doctor neighbours' Events } {
            param($seen)
            $words = $T.repair.pc
            $server = $seen.server
            if ($server.on) { Complete-Check ($words.Ok -f $server.name) }
            elseif ($server -and $server.can_wake -and (Test-FirstTry 'wake')) {
                Show-Mending $words.Mend
                $S.Repair.ServerPC = $server.name
                Start-Asking { New-HelperWork 'doctor wake' Events } { param($woken) if ($woken.awake) { Complete-Check ($T.repair.pc.Fixed -f $S.Repair.ServerPC) } else { Start-Check } }
            }
            elseif ($server) { Wait-Check ($words.You -f $server.name) }
            elseif ($seen.looked -and -not $seen.devices) { Wait-Check $words.Alone $T.repair.network.Button { Start-Process 'ms-settings:network' } }
            else { Complete-Check $(if (-not $seen.looked) { $words.Skip } elseif ($seen.devices -eq 1) { $words.One } else { $words.Some -f $seen.devices }) }
        }
    }
    server = {
        Start-Asking { New-HelperWork 'find' Events } {
            param($seen)
            $words = $T.repair.server
            $S.Found = $seen
            $wanted = if ($S.FromPlay) { [string]$S.Installed.server.id } else { [string]$S.AutoJoin }
            $all = @($seen.servers)
            $mine = @($all | Where-Object { -not $wanted -or $_.id -eq $wanted })
            if (@($mine | Where-Object { -not $_.problem }).Count) { Complete-Check $words.Ok; return }
            if ($mine.Count -eq 0) {
                if ($all.Count) { Exit-Repair { Show-Problem 'changed' }; return }
                Wait-Check ($words.You -f $(if ($S.Installed.installed) { [string]$S.Installed.server.name } elseif ($S.Server) { [string]$S.Server.name } else { $words.Somewhere }))
                return
            }
            $name = [string]$mine[0].name
            $S.ServerName = $name
            switch ([string]$mine[0].problem) {
                'Starting' { Wait-Check $words.Starting }
                'Version' { Exit-Repair { Show-Problem 'version' } }
                'Full' { Exit-Repair { Show-Problem 'full' } }
                'Impostor' { Exit-Repair { Show-Problem 'impostor' } }
                'Blocked' {
                    # This PC's own antivirus is the likelier cause when it has a firewall.
                    $firewalls = @($S.Repair.Firewalls | Where-Object { $_ })
                    if ($firewalls.Count) { Wait-Check ($words.Others -f ($firewalls -join ', ')) } else { Wait-Check ($words.Blocked -f $name) }
                }
                default { Wait-Check ($words.Refused -f $name) }
            }
        }
    }
    ports = {
        Start-Asking { New-HelperWork 'doctor ports' } {
            param($seen)
            $words = $T.repair.ports
            switch ([string]$seen.state) {
                'ours' {
                    if (Test-FirstTry 'ours') {
                        try { (Get-Process -Id $seen.process).Kill(); $S.Repair.PortsFixed = $words.Ours } catch { Write-SetupLog "the other copy stayed open: $($_.Exception.Message)" }
                        Start-Check
                    } else { Wait-Check $words.Restart }
                }
                'other' { Wait-Check ($words.You -f $seen.program) }
                'reserved' {
                    if (Test-FirstTry 'ports') {
                        Show-Mending "$($words.Mend) $($T.repair.asks)"
                        $S.Repair.PortsFixed = $words.Fixed
                        Start-Asking { New-RepairWork '-Ports' } { Start-Check }
                    } else { Wait-Check $words.Restart }
                }
                default { Complete-Check $(if ($S.Repair.PortsFixed) { $S.Repair.PortsFixed } else { $words.Ok }) }
            }
        }
    }
    files = {
        # Windows can mark files that came from the internet, and then not open them.
        try { Get-ChildItem -LiteralPath (Join-Path $S.ClientPath 'bin') -File | Unblock-File -ErrorAction SilentlyContinue } catch { }
        Start-Asking { New-HelperWork ('doctor files --client {0} --manifest {1}' -f (Quote $S.ClientPath), (Quote $P.Manifest)) } {
            param($seen)
            $words = $T.repair.files
            if ($seen.state -eq 'damaged') {
                Wait-Check $(if ($seen.damaged -eq 1) { $words.One } else { $words.Some -f $seen.damaged }) $words.Button { Exit-Repair { Start-FreshClient } }
                $S.Repair.AgainAt = $null
                return
            }
            if ($seen.state -eq 'ok' -and $S.Repair.Problem -ne 'client') { Complete-Check $words.Ok; return }
            # Connecting it again is what setup does with a client once it has its server.
            $S.Repair.Next = { Find-Servers ([string]$S.Installed.server.id) }
            $S.Repair.Checks = $S.Repair.Checks[0..$S.Repair.At]
            Complete-Check $(if ($seen.state -eq 'ok') { $words.Ok } else { $words.Unprepared })
        }
    }
    eve = {
        # A display setting this PC cannot show stops EVE as it opens. EVE makes a fresh
        # one; the old ones stay beside it.
        $folder = Join-Path $env:LOCALAPPDATA ('CCP\EVE\{0}_127.0.0.1\settings' -f ($S.ClientPath.ToLowerInvariant().Replace(':\', '_') -replace '[\\ ]', '_'))
        $fixed = $false
        foreach ($name in 'prefs.ini', 'core_public__.dat') {
            $file = Join-Path $folder $name
            try { if (Test-Path -LiteralPath $file) { Move-Item -LiteralPath $file -Destination "$file.old" -Force; $fixed = $true } } catch { Write-SetupLog "kept ${name}: $($_.Exception.Message)" }
        }
        if (Test-SmartAppControl) { Exit-Repair { Show-Screen 'sac' -Mode 'dim' -Primary { Start-Process 'windowsdefender://appbrowser' } -Secondary { Restart-Setup } }; return }
        Complete-Check $(if ($fixed) { $T.repair.eve.Fixed } else { $T.repair.eve.Ok })
    }
}

# Downloads EVE again in place of a damaged one, which is kept beside it.
function Start-FreshClient {
    $S.FromPlay = $false
    $S.Server = $S.Installed.server
    $S.AutoJoin = [string]$S.Server.id
    if ((Test-Path -LiteralPath $P.Client) -and $S.ClientPath -eq $P.Client) {
        for ($n = 1; Test-Path -LiteralPath "$($P.Client).old-$n"; $n++) { }
        [IO.Directory]::Move($P.Client, "$($P.Client).old-$n")
    }
    Show-Place
}

# ---- its card: a row for each check
$RowColors = @{ wait = '#56636F'; now = '#F3F7FB'; ok = '#F3F7FB'; you = '#FFE7C4' }
function Show-Repair([string]$Problem, [string[]]$Keys) {
    $S.Repair = @{ Problem = $Problem; Checks = $Keys; At = 0; Waiting = $false; Tried = @(); Answer = $null; Then = $null; AgainAt = $null; DoneAt = $null; Next = $null; Firewalls = @(); Rows = @{} }
    if ($headless) { return }
    $UI.HelpRows.Children.Clear()
    $number = 0
    foreach ($key in $Keys) {
        $number++
        $row = New-CheckRow $T.repair[$key].Name
        $S.Repair.Rows[$key] = $row
        [void]$UI.HelpRows.Children.Add($row.Line)
        Set-Check $key 'wait'
        if ($motion) { $row.Line.BeginAnimation([Windows.UIElement]::OpacityProperty, (New-Animation 1 0.35 -From 0 -Delay (0.06 * $number) -Ease)) }
    }
    Update-RepairTitle
    $UI.Copy.Visibility = 'Hidden'
    $UI.Primary.IsDefault = $false
    $UI.Help.Visibility = 'Visible'
    if ($motion) { $UI.Help.BeginAnimation([Windows.UIElement]::OpacityProperty, (New-Animation 1 0.25 -From 0 -Ease)) }
    if ($window.IsVisible) { [void]$UI.HelpClose.Focus() }
}
function Close-Repair {
    if ($null -eq $S.Repair) { return }
    Stop-AllWork
    $S.Repair = $null
    if ($headless) { return }
    $UI.Help.Visibility = 'Collapsed'
    $UI.HelpRows.Children.Clear()
    $UI.Copy.Visibility = 'Visible'
    $UI.Primary.IsDefault = $true
}
function Update-RepairTitle {
    $fix = $S.Repair
    $title = if ($fix.Waiting) { $T.repair.Waiting } elseif ($fix.At -ge $fix.Checks.Count) { $T.repair.Done } else { $T.repair.Title }
    if ($headless) { return }
    $UI.HelpTitle.Text = $title
    $UI.HelpFine.Visibility = if ($fix.Waiting) { 'Visible' } else { 'Hidden' }
    $UI.HelpAgain.Visibility = if ($fix.Waiting) { 'Visible' } else { 'Collapsed' }
}
function New-RowText([double]$Size, [string]$Color) {
    $text = New-Object Windows.Controls.TextBlock
    $text.FontSize = $Size; $text.Foreground = New-Brush $Color; $text.TextWrapping = 'Wrap'
    $text
}
function New-RowShape([string]$Geometry, [string]$Color, [double]$Thickness) {
    $shape = New-Object Windows.Shapes.Path
    $shape.Data = [Windows.Media.Geometry]::Parse($Geometry)
    $shape.Stroke = New-Brush $Color; $shape.StrokeThickness = $Thickness
    $shape.StrokeStartLineCap = 'Round'; $shape.StrokeEndLineCap = 'Round'; $shape.StrokeLineJoin = 'Round'
    $shape
}
function New-CheckRow([string]$Name) {
    $line = New-Object Windows.Controls.Grid
    $line.Margin = '0,0,0,16'; $line.MinHeight = 37
    foreach ($width in 'Auto', '*', 'Auto') { $column = New-Object Windows.Controls.ColumnDefinition; $column.Width = $width; $line.ColumnDefinitions.Add($column) }
    # The badge: a ring, an arc that turns while it looks, a tick, or a mark for the player.
    $badge = New-Object Windows.Controls.Grid
    $badge.Width = 30; $badge.Height = 30; $badge.Margin = '0,3,18,0'; $badge.VerticalAlignment = 'Top'
    $disc = New-Object Windows.Shapes.Ellipse
    $disc.StrokeThickness = 1.2
    $arc = New-RowShape 'M15,1.5 A13.5,13.5 0 0 1 28.5,15' '#7CCBFF' 2.2
    $turn = New-Object Windows.Media.RotateTransform 0, 15, 15
    $arc.RenderTransform = $turn
    $tick = New-RowShape 'M9.2,15.6 L13.3,19.6 L21,11.2' '#BFE3FF' 2
    $mark = New-RowShape 'M15,8.6 L15,16.2 M15,20.8 L15,21' '#FFE7C4' 2.4
    foreach ($part in $disc, $arc, $tick, $mark) { [void]$badge.Children.Add($part) }
    $words = New-Object Windows.Controls.StackPanel
    $words.VerticalAlignment = 'Center'
    [Windows.Controls.Grid]::SetColumn($words, 1)
    $title = New-RowText 16 '#F3F7FB'; $title.Text = $Name
    $says = New-RowText 13.5 '#93A3B3'; $says.Margin = '0,3,0,0'
    [void]$words.Children.Add($title); [void]$words.Children.Add($says)
    $press = New-Object Windows.Controls.Button
    $press.Style = $window.FindResource('PillSecondary')
    $press.Height = 36; $press.MinWidth = 0; $press.Padding = '18,0'; $press.FontSize = 13; $press.Margin = '16,0,0,0'; $press.VerticalAlignment = 'Center'; $press.Visibility = 'Collapsed'
    $press.Add_Click({ $do = $this.Tag; if ($do) { & $do } })
    [Windows.Controls.Grid]::SetColumn($press, 2)
    foreach ($part in $badge, $words, $press) { [void]$line.Children.Add($part) }
    @{ Line = $line; Disc = $disc; Arc = $arc; Turn = $turn; Tick = $tick; Mark = $mark; Title = $title; Says = $says; Press = $press; State = '' }
}
# wait (its turn has not come), now (looking or repairing), ok, or you (the player's turn)
function Set-Check([string]$Key, [string]$State, [string]$Words, [string]$Button, [scriptblock]$Press) {
    if ($headless) { Write-SetupLog "check ${Key}: $State $Words"; return }
    $row = $S.Repair.Rows[$Key]
    if ($null -eq $row) { return }
    $row.Title.Foreground = New-Brush $RowColors[$State]
    $row.Says.Text = $Words
    $row.Says.Visibility = if ($Words) { 'Visible' } else { 'Collapsed' }
    $row.Press.Content = $Button; $row.Press.Tag = $Press
    $row.Press.Visibility = if ($Button) { 'Visible' } else { 'Collapsed' }
    if ($row.State -eq $State) { return }
    $row.State = $State
    $row.Arc.Visibility = if ($State -eq 'now') { 'Visible' } else { 'Hidden' }
    $row.Tick.Visibility = if ($State -eq 'ok') { 'Visible' } else { 'Hidden' }
    $row.Mark.Visibility = if ($State -eq 'you') { 'Visible' } else { 'Hidden' }
    $row.Disc.Fill = New-Brush $(switch ($State) { 'ok' { '#267CCBFF' } 'you' { '#26FFE7C4' } default { '#0AFFFFFF' } })
    $row.Disc.Stroke = New-Brush $(switch ($State) { 'ok' { '#667CCBFF' } 'you' { '#80FFE7C4' } default { '#22FFFFFF' } })
    $angle = [Windows.Media.RotateTransform]::AngleProperty; $opacity = [Windows.UIElement]::OpacityProperty
    $row.Turn.BeginAnimation($angle, $null); $row.Mark.BeginAnimation($opacity, $null)
    if (-not $motion) { return }
    if ($State -eq 'now') {
        $spin = New-Animation 360 1.1 -From 0; $spin.RepeatBehavior = [Windows.Media.Animation.RepeatBehavior]::Forever
        [Windows.Media.Animation.Timeline]::SetDesiredFrameRate($spin, 40)
        $row.Turn.BeginAnimation($angle, $spin)
    }
    elseif ($State -eq 'ok') { $row.Tick.BeginAnimation($opacity, (New-Animation 1 0.35 -From 0 -Ease)) }
    elseif ($State -eq 'you') {
        $pulse = New-Animation 0.35 1.1 -From 1; $pulse.AutoReverse = $true; $pulse.RepeatBehavior = [Windows.Media.Animation.RepeatBehavior]::Forever
        [Windows.Media.Animation.Timeline]::SetDesiredFrameRate($pulse, 20)
        $row.Mark.BeginAnimation($opacity, $pulse)
    }
}

# ---------------------------------------------------------------- rehearsal endings
function Finish-Headless([int]$Code) {
    if (-not $headless -or $S.Finished) { return }
    Write-SetupLog "finished with code $Code on $($S.Screen)"
    $S.ExitCode = $Code; $S.Finished = $true
}

# ---------------------------------------------------------------- light
# Waves are drawn behind the gate and motes in front of it, only while the window can be
# seen.
$GateX = 405.42; $GateY = 239.56        # the middle of the gate (Setup.xaml)
$Horizon = 606
function Test-Lively { -not $headless -and $motion -and $window.IsVisible -and $window.WindowState -ne 'Minimized' }
# A wave leaves the gate: one for each round of the search that really went out.
function New-Waves {
    $UI.Waves = @()
    foreach ($i in 1..4) {
        $wave = New-Object Windows.Shapes.Ellipse
        $wave.Width = 167.64; $wave.Height = 200.2; $wave.Stroke = New-Brush '#9FD6FF'; $wave.StrokeThickness = 1.6; $wave.Opacity = 0
        [Windows.Controls.Canvas]::SetLeft($wave, 321.6); [Windows.Controls.Canvas]::SetTop($wave, 139.46)
        $wave.RenderTransformOrigin = '0.5,0.5'
        $grow = New-Object Windows.Media.ScaleTransform 1, 1
        $both = New-Object Windows.Media.TransformGroup
        $both.Children.Add($grow); $both.Children.Add((New-Object Windows.Media.RotateTransform 32.7))
        $wave.RenderTransform = $both
        [void]$UI.Stream.Children.Add($wave)
        $UI.Waves += , @($wave, $grow)
    }
    $UI.NextWave = 0
}
function Start-Wave {
    if ($headless -or -not (Test-Lively)) { return }
    $wave, $grow = $UI.Waves[$UI.NextWave % $UI.Waves.Count]
    $UI.NextWave++
    $wave.BeginAnimation([Windows.UIElement]::OpacityProperty, (New-Animation 0 2.6 -From 0.6))
    foreach ($axis in [Windows.Media.ScaleTransform]::ScaleXProperty, [Windows.Media.ScaleTransform]::ScaleYProperty) { $grow.BeginAnimation($axis, (New-Animation 4.2 2.6 -From 0.9 -Ease)) }
    # The gate's heart beats with it.
    $beat = New-Animation 0.07 1.1 -From 0.3 -Ease
    $UI.GateCore.BeginAnimation([Windows.UIElement]::OpacityProperty, $beat)
    $UI.CoreGlow.BeginAnimation([Windows.UIElement]::OpacityProperty, (New-Animation 0.12 1.1 -From 0.34 -Ease))
}
function New-Mote([double]$Size, [string]$Color) {
    $mote = New-Object Windows.Shapes.Ellipse
    $mote.Width = $Size; $mote.Height = $Size; $mote.Opacity = 0
    $fill = New-Object Windows.Media.RadialGradientBrush
    foreach ($stop in @(@('#FFFFFFFF', 0), @($Color, 0.35), @('#00FFFFFF', 1))) { $fill.GradientStops.Add((New-Object Windows.Media.GradientStop ([Windows.Media.ColorConverter]::ConvertFromString($stop[0])), $stop[1])) }
    $fill.Freeze()
    $mote.Fill = $fill
    [void]$UI.Motes.Children.Add($mote)
    $mote
}
# One mote of light flies from the horizon into the gate.
function Start-Mote($Mote, [double]$FromX, [double]$Seconds, [double]$Delay = 0, [double]$Brightness = 0.9) {
    $half = $Mote.Width / 2
    $x = New-Object Windows.Media.Animation.DoubleAnimation ($FromX - $half), ($GateX - $half), ([Windows.Duration][TimeSpan]::FromSeconds($Seconds))
    $y = New-Object Windows.Media.Animation.DoubleAnimation ($Horizon - $half), ($GateY - $half), ([Windows.Duration][TimeSpan]::FromSeconds($Seconds))
    $bend = New-Object Windows.Media.Animation.SineEase; $bend.EasingMode = 'EaseIn'; $x.EasingFunction = $bend
    $rise = New-Object Windows.Media.Animation.QuadraticEase; $rise.EasingMode = 'EaseIn'; $y.EasingFunction = $rise
    $light = New-Object Windows.Media.Animation.DoubleAnimationUsingKeyFrames
    foreach ($key in @(@(0, 0), @($Brightness, 0.25), @($Brightness, 0.8), @(0, 1))) { $light.KeyFrames.Add((New-Object Windows.Media.Animation.LinearDoubleKeyFrame $key[0], ([Windows.Media.Animation.KeyTime]::FromPercent($key[1])))) }
    $light.Duration = [Windows.Duration][TimeSpan]::FromSeconds($Seconds)
    foreach ($a in $x, $y, $light) { $a.BeginTime = [TimeSpan]::FromSeconds($Delay); [Windows.Media.Animation.Timeline]::SetDesiredFrameRate($a, 40) }
    $Mote.BeginAnimation([Windows.Controls.Canvas]::LeftProperty, $x)
    $Mote.BeginAnimation([Windows.Controls.Canvas]::TopProperty, $y)
    $Mote.BeginAnimation([Windows.UIElement]::OpacityProperty, $light)
}
# The server answers: its signal comes over the horizon and lights the gate.
function Start-Signal {
    if ($headless -or -not (Test-Lively)) { return }
    if ($null -eq $UI.Signal) {
        $UI.Signal = @()
        for ($i = 0; $i -lt 10; $i++) { $UI.Signal += New-Mote (20 - 1.6 * $i) '#CC7CCBFF' }
    }
    for ($i = 0; $i -lt $UI.Signal.Count; $i++) { Start-Mote $UI.Signal[$i] 690 0.9 (0.028 * $i) (0.95 - 0.08 * $i) }
    $opacity = [Windows.UIElement]::OpacityProperty
    $UI.GateCore.BeginAnimation($opacity, (New-Animation 0.62 1.0 -From 0.07 -Delay 0.85 -Ease))
    $UI.CoreGlow.BeginAnimation($opacity, (New-Animation 0.55 1.3 -From 0.12 -Delay 0.85 -Ease))
    $UI.Shockwave.BeginAnimation($opacity, (New-Animation 0 1.4 -From 0.7 -Delay 0.9))
    foreach ($axis in [Windows.Media.ScaleTransform]::ScaleXProperty, [Windows.Media.ScaleTransform]::ScaleYProperty) { $UI.ShockScale.BeginAnimation($axis, (New-Animation 3 1.4 -From 1 -Delay 0.9 -Ease)) }
}
# The download as light on its way into the gate: the faster it really arrives, the
# more of it there is, and when it stops, so does the light.
function Update-Stream {
    if ($S.Screen -ne 'download' -or -not (Test-Lively)) { return }
    $samples = $S.DownloadSamples
    if ($null -eq $samples -or $samples.Count -lt 2) { return }
    $span = $samples[-1][0] - $samples[0][0]
    if ($span -le 0) { return }
    $rate = ($samples[-1][1] - $samples[0][1]) / $span / 1e6
    if ($rate -le 0.02) { return }
    if ($null -eq $UI.Swarm) {
        $UI.Swarm = @(foreach ($i in 1..34) { New-Mote (7 + ($i % 5) * 2.2) $(if ($i % 3) { '#CC9FD6FF' } else { '#CCFFE7C4' }) })
        $UI.NextMote = 0
        $UI.Chance = New-Object Random
    }
    if ($UI.Chance.NextDouble() -gt 0.25 + $rate / 30) { return }
    $mote = $UI.Swarm[$UI.NextMote % $UI.Swarm.Count]
    $UI.NextMote++
    Start-Mote $mote (60 + 700 * $UI.Chance.NextDouble()) (2.4 + 1.2 * $UI.Chance.NextDouble()) 0 (0.5 + 0.4 * $UI.Chance.NextDouble())
}

# =============================================================================== the window
function New-ClientWindow {
    $w = New-GateWindow $WindowTitle
    foreach ($name in 'Motes', 'Help', 'HelpTitle', 'HelpRows', 'HelpFine', 'HelpAgain', 'HelpClose') { $UI[$name] = $w.FindName($name) }
    $UI.HelpAgain.Content = $T.repair.Again; $UI.HelpClose.Content = $T.repair.Close; $UI.HelpFine.Text = $T.repair.Waits
    New-Waves
    $w
}

# =============================================================================== render mode
if ($RenderTo) {
    $window = New-ClientWindow
    $frame = New-RenderFrame
    function Reset-Scene { $S.Mode = ''; $S.Dial = 0; $UI.DialValue.Value = 0; $UI.Ring.Visibility = 'Hidden'; foreach ($w in $UI.Waves) { $w[0].Opacity = 0 }; foreach ($m in @($UI.Signal) + @($UI.Swarm)) { if ($m) { $m.Opacity = 0 } } }
    function Set-Wave([int]$Index, [double]$Scale, [double]$Light) { $UI.Waves[$Index][0].Opacity = $Light; $UI.Waves[$Index][1].ScaleX = $UI.Waves[$Index][1].ScaleY = $Scale }
    function Set-Mote($Mote, [double]$X, [double]$Y, [double]$Light) { [Windows.Controls.Canvas]::SetLeft($Mote, $X); [Windows.Controls.Canvas]::SetTop($Mote, $Y); $Mote.Opacity = $Light }
    $noop = { }
    Reset-Scene; Show-Screen 'welcome' -Mode 'dormant' -Primary $noop; Save-Frame 'welcome'
    Reset-Scene; Show-Screen 'search' -Mode 'search'; $UI.GateCore.Opacity = 0.26; $UI.CoreGlow.Opacity = 0.3
    Set-Wave 0 1.25 0.5; Set-Wave 1 2.1 0.34; Set-Wave 2 3.1 0.16; Save-Frame 'search'
    $S.Found = [pscustomobject]@{ servers = @([pscustomobject]@{ id = 'a'; name = 'ATTIC-HP'; pilots = 2; this_pc = $false; problem = $null }); connected = $true }
    Reset-Scene; Show-Server; $UI.GateCore.Opacity = 0.62; $UI.CoreGlow.Opacity = 0.55
    Save-Frame 'found'
    $S.Found.servers += [pscustomobject]@{ id = 'b'; name = 'LOUNGE-PC'; pilots = 0; this_pc = $false; problem = $null }
    Reset-Scene; Show-Server; $UI.GateCore.Opacity = 0.62; $UI.CoreGlow.Opacity = 0.55; Save-Frame 'found-several'
    Reset-Scene; Show-Problem 'server'; Save-Frame 'notfound'
    Show-Repair 'server' $RepairChecks.server; Save-Frame 'repair-start'
    Set-Check 'network' 'ok' $T.repair.network.Ok; Set-Check 'firewall' 'ok' $T.repair.firewall.Fixed; Set-Check 'pc' 'now' $T.repair.pc.Mend; Save-Frame 'repair-working'
    Set-Check 'pc' 'ok' ($T.repair.pc.Fixed -f 'ATTIC-HP'); Set-Check 'server' 'you' ($T.repair.server.You -f 'ATTIC-HP'); $S.Repair.Waiting = $true; Update-RepairTitle; Save-Frame 'repair-waiting'
    Set-Check 'network' 'you' $T.repair.network.You $T.repair.network.Button { }; foreach ($k in 'firewall', 'pc', 'server') { Set-Check $k 'wait' }; Save-Frame 'repair-network'
    Set-Check 'network' 'ok' $T.repair.network.Ok; Set-Check 'firewall' 'ok' $T.repair.firewall.Ok; Set-Check 'pc' 'ok' ($T.repair.pc.Ok -f 'ATTIC-HP'); Set-Check 'server' 'ok' $T.repair.server.Ok; $S.Repair.Waiting = $false; $S.Repair.At = 4; Update-RepairTitle; Save-Frame 'repair-done'
    Show-Repair 'eve' $RepairChecks.eve; Set-Check 'files' 'ok' $T.repair.files.Ok; Set-Check 'ports' 'ok' $T.repair.ports.Fixed; Set-Check 'eve' 'now' $T.repair.eve.Now; Save-Frame 'repair-eve'
    Close-Repair
    foreach ($name in 'blocked', 'refused', 'changed', 'version', 'starting', 'network', 'busy', 'eve', 'client') { $S.ServerName = 'ATTIC-HP'; Reset-Scene; Show-Problem $name; Save-Frame "problem-$name" }
    Reset-Scene; Show-Screen 'haveeve' -Mode 'dim' -Line 'C:\Program Files (x86)\CCP\EVE' -Primary $noop -Secondary $noop; Save-Frame 'haveeve'
    Reset-Scene; Show-Screen 'place' -Mode 'dim' -Line 'C:\Games\Crucysian' -Fine ($T.placefine -f 20, 55) -Primary $noop -Secondary $noop; Save-Frame 'place'
    Reset-Scene; $S.Downloading = $true; Show-Screen 'download' -Mode 'charging' -Line ('2.9 GB of 5.0 GB  {0}  38.4 MB/s' -f [char]0x00B7); Set-Dial 0.59; $UI.DialValue.Value = 0.59
    $chance = New-Object Random 7
    $UI.Swarm = @(foreach ($i in 1..30) { New-Mote (7 + ($i % 5) * 2.2) $(if ($i % 3) { '#CC9FD6FF' } else { '#CCFFE7C4' }) })
    foreach ($m in $UI.Swarm) { $way = $chance.NextDouble(); $x = 60 + 700 * $chance.NextDouble(); Set-Mote $m ($x + ($GateX - $x) * (1 - [Math]::Cos($way * [Math]::PI / 2))) ($Horizon + ($GateY - $Horizon) * $way * $way) (0.4 + 0.5 * $chance.NextDouble()) }
    Save-Frame 'download'
    Reset-Scene; Show-Screen 'preparing' -Mode 'charging' -Name 'ATTIC-HP' -Dial 0.5; $UI.Ring.Visibility = 'Visible'; $UI.DialValue.Value = 0.67; Save-Frame 'preparing'
    Reset-Scene; Show-Screen 'ready' -Mode 'open' -Name 'ATTIC-HP' -Primary $noop; $UI.GateCore.Opacity = 1; $UI.CoreGlow.Opacity = 0.9; $UI.Limb.Opacity = 1; $UI.Shockwave.Opacity = 0; $UI.Copy.Opacity = 1; Save-Frame 'ready'
    Reset-Scene; Show-Screen 'opening' -Mode 'open' -Name 'ATTIC-HP'; $UI.GateCore.Opacity = 1; $UI.CoreGlow.Opacity = 0.9; $UI.Limb.Opacity = 1; Save-Frame 'opening'
    exit 0
}

# =============================================================================== run
$mutex = New-SingleInstance 'CrucysianClientSetup'
$timer = New-Object Windows.Threading.DispatcherTimer
$timer.Interval = [TimeSpan]::FromMilliseconds(100)
$timer.Add_Tick({
    try {
        Update-Lanes
        Update-DownloadScreen
        Update-Stream
        Update-Play
        Update-Repair
        if ($S.WaitingForEve -and -not (Test-EveRunning $S.ClientPath)) { $S.WaitingForEve = $false; Start-Prepare }
        if ($S.WaitingFor -and [DateTime]::UtcNow -ge $S.WaitingFor) { Restart-Setup }
        if ($headless) {
            # A rehearsal takes the first choice of every screen that asks.
            if ($S.Screen -in 'welcome', 'found', 'haveeve', 'place' -and $S.Lanes.Count -eq 0 -and $S.Primary) { $press = $S.Primary; $S.Primary = $null; & $press }
            if ($S.Finished) { $timer.Stop(); [Windows.Threading.Dispatcher]::CurrentDispatcher.InvokeShutdown() }
        }
    } catch {
        Write-SetupLog ('unexpected: ' + ($_ | Out-String))
        if ($headless) { $S.ExitCode = 1; $S.Finished = $true; $timer.Stop(); [Windows.Threading.Dispatcher]::CurrentDispatcher.InvokeShutdown(); return }
        Stop-AllWork
        Show-Screen 'failed' -Mode 'dim' -Line 'Something interrupted setup. Try again.' -Primary { Restart-Setup }
    }
})

if ($headless) {
    if ($Problem) { Start-Repair $Problem } else { Show-Screen 'welcome' -Mode 'dormant' -Primary { Find-Servers } }
    $timer.Start()
    [Windows.Threading.Dispatcher]::Run()
    Stop-AllWork
    $mutex.ReleaseMutex(); $mutex.Dispose()
    exit $S.ExitCode
}

$window = New-ClientWindow
Connect-GateWindow -OnEscape { if ($S.Repair) { Close-Repair; $true } }
$UI.HelpAgain.Add_Click({ $again = $S.Repair.Problem; Close-Repair; Start-Repair $again })
$UI.HelpClose.Add_Click({ Close-Repair })
$window.Add_Closed({ $timer.Stop(); Stop-Ambience; Stop-AllWork })
$window.Add_ContentRendered({ Start-Ambience })

# What is here already decides the first screen. It is one quick look at this folder.
if ($installable) {
    $look = New-HelperWork 'status'
    $look.RunSynchronously()
    if (-not $look.Error) { $S.Installed = Get-ResultJson $look }
}
if ($S.Installed.installed) {
    $S.ServerName = [string]$S.Installed.server.name
    $S.ClientPath = [string]$S.Installed.client
    $S.FromPlay = [bool]$Problem
}
if (-not $installable) { Show-Screen 'moved' -Mode 'dim' -Primary { Close-Setup } }
elseif ($Problem -eq 'finding' -and $S.Installed.ready) { $window.Add_ContentRendered({ Start-Play }); Show-Screen 'opening' -Mode 'open' -Name $S.ServerName }
elseif ($Problem -and $Problem -ne 'finding') { Show-Problem $Problem }
elseif ($S.Installed.ready) { Show-Screen 'allset' -Mode 'open' -Name $S.ServerName -Primary { Start-Play } -Secondary { Find-Servers } }
elseif ($S.Installed.installed) { Show-Problem 'client' }
else { Show-Screen 'welcome' -Mode 'dormant' -Primary { Find-Servers } }
$timer.Start()
try { [void]$window.ShowDialog() } finally { $timer.Stop(); Stop-AllWork; $mutex.ReleaseMutex(); $mutex.Dispose() }
