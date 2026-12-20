# Crucysian Setup: the first thing a new player runs. One native window (WPF), no
# browser, no administrator rights, nothing installed outside this folder.
#
#   Setup.bat                normal use
#   Setup.bat -Dev           also shows details on problems (diagnostics)
#   -Dev -Rehearse           the whole flow without a window, for a fresh-copy rehearsal
#                            (-ClientPath reads an existing client and never prepares it)
#   -Dev -RenderTo <folder>  draws every screen offscreen to PNG files
#   -Dev -MeasureIdle        shows the window, measures first frame and idle CPU, closes
#
# Progress only moves on measured completed work (bytes, entries, cargo's unit count,
# completed stages); see SETUP_DESIGN.md.
param(
    [switch]$Dev,
    [switch]$Rehearse,
    [string]$RenderTo,
    [switch]$MeasureIdle,
    [string]$ClientPath
)
$ErrorActionPreference = 'Stop'
if (($Rehearse -or $RenderTo -or $MeasureIdle -or $ClientPath) -and -not $Dev) { exit 2 }
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location -LiteralPath $root
. (Join-Path $PSScriptRoot 'Native.ps1')
Use-ModernTls
Import-SetupNative -Cache (Join-Path $root '_local\setup\cache')
$headless = [bool]$Rehearse
if (-not $headless) { [void][Crucysian.Setup.Native]::UsePerMonitorDpi() }
. (Join-Path $PSScriptRoot 'Work.ps1')
. (Join-Path $PSScriptRoot 'Gate.ps1')
. (Join-Path $PSScriptRoot 'Pilots.ps1')

$WindowTitle = 'Crucysian Setup'

# ---------------------------------------------------------------- places and pins
# A Crucysian program, decided as scripts\program.bat decides: built from source in a
# copy that holds the universe builder's source, or in any copy when
# CRUCYSIAN_FROM_SOURCE=1 (except the builder and the LAN client, whose source is not
# public); otherwise the ready-made one in bin, so a player's setup builds nothing.
function Get-Program([string]$Package) {
    $source = (Test-Path -LiteralPath (Join-Path $root 'crates\builder\Cargo.toml')) -or
        ($env:CRUCYSIAN_FROM_SOURCE -eq '1' -and $Package -notin 'crucysian-builder', 'crucysian-client')
    $dir = if ($source) { 'target\release' } else { 'bin' }
    @{ Path = Join-Path $root "$dir\$Package.exe"; FromSource = $source }
}
$Builder = Get-Program 'crucysian-builder'
$Server = Get-Program 'crucysian-server'
$MarketServer = Get-Program 'crucysian-market-server'
$MarketSeed = Get-Program 'crucysian-market-seed'
$Pilots = Get-Program 'crucysian-pilots'
$LanClient = Get-Program 'crucysian-client'
# Only a copy that builds something gets the build tools and the build steps.
$Building = $Builder.FromSource -or $Server.FromSource
$P = @{
    Setup         = Join-Path $root '_local\setup'
    State         = Join-Path $root '_local\setup\state.json'
    Log           = Join-Path $root '_local\setup\setup.log'
    Downloads     = Join-Path $root '_local\setup\downloads'
    Builder       = $Builder.Path
    Server        = $Server.Path
    MarketServer  = $MarketServer.Path
    MarketSeed    = $MarketSeed.Path
    Pilots        = $Pilots.Path
    LanClient     = $LanClient.Path
    ClientSetup   = Join-Path $root 'ClientSETUP'
    Config        = Join-Path $root 'config\default.toml'
    LocalConfig   = Join-Path $root 'config\local.toml'
    Manifest      = Join-Path $PSScriptRoot 'client-360229.json'
    Client        = Join-Path $root 'Client'
    ClientPartial = Join-Path $root 'Client.partial'
    SevenZip      = Join-Path $root '_local\toolchain\7zip\7zr.exe'
    Assets        = Join-Path $root 'scripts\assets'
}
# Free space asked for, rounded up from measured sizes (SETUP_DESIGN.md section 2):
# tools, build and universe about 3.3 GB at peak.
$SetupFreeBytes = 4GB
$Steps = 6
$StepLines = @{ 1 = 'Getting the tools'; 2 = 'Setting up the tools'; 3 = 'Building your server'; 4 = 'Connecting your client'; 5 = 'Creating your universe'; 6 = 'Seeding your market' }
# The steps this copy shows, one dot each: the tool and build steps only where something
# is built from source.
$StepList = if ($Building) { @(1, 2, 3, 4, 5, 6) } else { @(4, 5, 6) }
# Each step's share of the dial, after how long it takes in a first setup (the shown
# steps' shares are scaled to the whole dial). Building the server is most of a
# from-source setup; without it, creating the universe is. Within a step the dial moves
# only as measured work finishes.
$StepShares = @{ 1 = 0.065; 2 = 0.025; 3 = 0.78; 4 = 0.005; 5 = 0.045; 6 = 0.08 }
# Step 5's parts, after a fresh setup on 5 Dec 2026: making the universe 2.6 s, the
# server's check 0.3 s and its services check 6.7 s.
$UniverseSpans = @{ Build = @(0.0, 0.27); Check = @(0.27, 0.3); Services = @(0.3, 1.0) }
# The "startup:" lines the server prints while its services check prepares them.
$ServicesCheckStages = 8
# The builder's own build, where its source is here, takes this share of step 3.
$BuilderBuildShare = 0.16
# The server build's last four parts take most of its time: storage, the server itself,
# then its two programs. Each one's share of that build, in the order they finish; every
# part before them shares what is left. From a fresh release build of 339 s (5 Dec 2026,
# 12 cores): 187 parts by 45 s, then 57 s, 112 s, 17 s and 108 s.
$ServerBuildTail = @(0.17, 0.33, 0.05, 0.32)
# Before a first build compiles, cargo looks its packages up on crates.io, then downloads
# them. Their shares of that build (compiling has the rest), from the fresh public
# rehearsal of 5 Dec 2026: 40 s (with rustup's own 4 s first) and 7 s of 387 s.
$CargoLookupShare = 0.10
$CargoDownloadShare = 0.02

# ---------------------------------------------------------------- every word the user sees
$T = $SharedWords + @{
    welcome   = @{ Title = 'Welcome to Crucible'; Line = "Your own EVE universe. We${Q}ll set up everything for you."; Primary = 'Get started' }
    checks    = @{ Title = 'Checking your PC'; Line = 'This only takes a moment.' }
    move      = @{ Title = "Let${Q}s move Crucysian"; Primary = 'Move it for me' }
    sac       = @{ Title = 'Windows is blocking new apps'; Line = 'Smart App Control stops this PC running the server we build. You can turn it off in Windows Security.'; Primary = 'Open Windows Security'; Secondary = 'Try again' }
    picker    = @{ Title = "Where${Q}s your EVE client?"; Line = "We couldn${Q}t find Crucible on this PC."; Primary = 'Download it for me'; Secondary = 'I already have it' }
    wrong     = @{ Title = "That${Q}s not Crucible"; Line = 'Choose the folder with eve.exe in it.'; Primary = 'Choose again'; Secondary = 'Download it for me' }
    changed   = @{ Title = 'This client has been changed'; Line = 'We need an untouched Crucible client.'; Primary = 'Download it for me'; Secondary = 'Choose another' }
    serveron  = @{ Title = 'Close your server first'; Line = "Your universe is running. Close its window, and we${Q}ll carry on."; Primary = 'Try again' }
    preparing = @{ Title = 'Preparing your universe' }
    ready     = @{ Title = "You${Q}re ready to fly"; Line = 'Your universe is waiting.'; Primary = 'Play' }
    readylan  = @{ Title = "You${Q}re ready to fly"; Line = 'Copy the ClientSETUP folder to your other PCs to play there too.'; Primary = 'Play'; Secondary = 'Show the folder' }
    lan       = @{ Title = 'Opening your server to your LAN'; Line = 'If Windows asks, choose Yes.' }
    lanready  = @{ Title = 'LAN is on'; Line = 'Copy the ClientSETUP folder to your other PCs, then open ClientSETUP there.'; Primary = 'Show the folder'; Secondary = 'Done'; Restart = 'Your server is running. Restart it first.' }
    lanfailed = @{ Title = "Other PCs can${Q}t join yet"; Primary = 'Try again'; Secondary = 'Not now' }
    allset    = @{ Title = "You${Q}re all set"; Line = 'Your universe is ready.'; Primary = 'Play'; Secondary = 'Settings' }
    settings  = @{ Title = 'Your universe'; Line = 'Choose how it runs. You can change this any time in Setup.'; First = 'Continue'; Save = 'Save'; Cancel = 'Cancel'
                   Gm = 'Game master'; GmOn = 'The first account to log in gets GM commands.'; GmOff = 'No account gets GM commands.'; GmDev = 'Development mode makes everyone a game master.'
                   Time = 'Game time'; TimeOn = 'New accounts get a {0}-day trial, as in Crucible.'; TimeOff = 'Everyone plays without their time running out.'; TimeDev = 'Development mode turns game time off.'
                   Lan = 'LAN'; LanOn = 'Other PCs on your home network can join. Nobody outside it can.'; LanOff = 'Only this PC can join.'; LanDev = 'Development mode keeps your server to this PC.'
                   Dev = 'Development mode'; DevNote = 'For testing: any password works and everyone is a game master. Only this PC can join.'
                   Running = 'Your server is running. Restart it to use these settings.'; NotSaved = "Couldn${Q}t save these settings. Check that this folder isn${Q}t read-only."
                   LoopbackOnly = 'Development mode needs a server only this PC can join.'; NotRead = "Couldn${Q}t open your settings. Try again." }
    fix       = @{ Title = "Let${Q}s fix one thing"; Primary = 'Fix it' }
    opening   = @{ Title = 'Opening your universe'; Line = 'Starting your server' }
}

# ---------------------------------------------------------------- state
$S = New-WorkState
$S.Step = @{ 1 = 0.0; 2 = 0.0; 3 = 0.0; 4 = 0.0; 5 = 0.0; 6 = 0.0 }
$S.ClientReady = $false
$S.LastLog = 0
New-Item -ItemType Directory -Force -Path $P.Setup | Out-Null
if (Test-Path -LiteralPath $P.Log) { Remove-Item -LiteralPath $P.Log -Force -ErrorAction SilentlyContinue }

# ---------------------------------------------------------------- configuration (read only)
function Get-TomlValue([string]$Section, [string]$Key) {
    $value = $null
    foreach ($file in @($P.Config, $P.LocalConfig)) {
        if (-not (Test-Path -LiteralPath $file)) { continue }
        $current = ''
        foreach ($line in [IO.File]::ReadAllLines($file)) {
            if ($line -match '^\s*\[([^\]]+)\]\s*$') { $current = $Matches[1]; continue }
            if ($current -eq $Section -and $line -match "^\s*$([regex]::Escape($Key))\s*=\s*(""([^""]*)""|'([^']*)')") {
                $value = if ($Matches[2] -ne $null -and $Matches[1].StartsWith('"')) { $Matches[2] } else { $Matches[3] }
            }
        }
    }
    $value
}
function Get-CatalogFiles {
    $files = @()
    $current = ''
    foreach ($line in [IO.File]::ReadAllLines($P.Config)) {
        if ($line -match '^\s*\[([^\]]+)\]\s*$') { $current = $Matches[1]; continue }
        if ($current -eq 'catalogs' -and $line -match '^\s*\w+\s*=\s*"([^"]+)"') { $files += Join-Path $root $Matches[1] }
    }
    $files
}
function Resolve-ProjectPath([string]$Path) {
    if (-not $Path) { return $null }
    if ($Path.StartsWith('\\?\')) { $Path = $Path.Substring(4) }
    if (-not [IO.Path]::IsPathRooted($Path)) { $Path = Join-Path $root $Path }
    [IO.Path]::GetFullPath($Path)
}
function Get-GamePort {
    $listen = Get-TomlValue 'server' 'listen'
    if ($listen -match ':(\d+)$') { [int]$Matches[1] } else { 26000 }
}
# Whether the server listens on its game port: a look at this PC's listeners, a few
# milliseconds. (Connecting instead waits out Windows' retries when nothing listens.)
function Test-ServerRunning {
    $port = Get-GamePort
    foreach ($listener in [Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties().GetActiveTcpListeners()) { if ($listener.Port -eq $port) { return $true } }
    $false
}

function Find-Client {
    if ($ClientPath) { return $(if ((Test-ClientFolder $ClientPath) -eq 'ok') { [IO.Path]::GetFullPath($ClientPath) } else { $null }) }
    $candidates = @(
        (Resolve-ProjectPath (Get-TomlValue 'client' 'path')),
        $P.Client,
        (Join-Path (Split-Path -Parent $root) 'Client'),
        (Join-Path ${env:ProgramFiles(x86)} 'CCP\EVE'),
        (Join-Path $env:ProgramFiles 'CCP\EVE'),
        # Never C:\EVE: today's EVE launcher installs there, not Crucible.
        'C:\Games\EVE', (Join-Path $env:USERPROFILE 'EVE')
    ) | Where-Object { $_ } | Select-Object -Unique
    foreach ($c in $candidates) { if ((Test-ClientFolder $c) -eq 'ok') { return [IO.Path]::GetFullPath($c) } }
    $null
}
# The game catalogs need no step here: the universe builder writes any that are
# missing when it makes the universe.

# The package names a first build looks up on crates.io: Cargo.lock's registry packages.
function Get-RegistryNameCount {
    $names = New-Object 'System.Collections.Generic.HashSet[string]'
    $name = $null
    foreach ($line in [IO.File]::ReadAllLines((Join-Path $root 'Cargo.lock'))) {
        if ($line -eq '[[package]]') { $name = $null }
        elseif ($line -match '^name = "(.+)"$') { $name = $Matches[1] }
        elseif ($line.StartsWith('source = "registry+') -and $name) { [void]$names.Add($name) }
    }
    $names.Count
}
# Cargo's measured progress as a share of its time: packages looked up and downloaded,
# then parts compiled, where the last ones count for their shares in $Tail. Only
# finished work counts.
function Get-CargoFraction([Crucysian.Setup.ProcessWork]$Work, [double[]]$Tail, [long]$Lookups) {
    $total = $Work.Total; $done = $Work.Completed
    if ($total -le 0) {
        if ($Work.DownloadsLeft -ge 0) { return $CargoLookupShare + $CargoDownloadShare * $Work.Downloaded / [Math]::Max(1, $Work.Downloaded + $Work.DownloadsLeft) }
        if ($Lookups -gt 0) { return $CargoLookupShare * [Math]::Min(1.0, $Work.Fetched / $Lookups) }
        return 0.0
    }
    $before = $total - $Tail.Count
    $rest = 1.0
    foreach ($share in $Tail) { $rest -= $share }
    $fraction = $rest * $(if ($before -le 0) { 1.0 } else { [Math]::Min(1.0, $done / $before) })
    for ($i = 0; $i -lt $Tail.Count; $i++) { if ($done -gt $before + $i) { $fraction += $Tail[$i] } }
    $prepared = $CargoLookupShare + $CargoDownloadShare
    $prepared + (1.0 - $prepared) * [Math]::Min(1.0, $fraction)
}
# What the build is doing, for the line under the dial; $null before it compiles.
function Get-BuildActivity {
    $lane = $null
    foreach ($l in $S.Lanes) { if ($l.Name -eq 'build') { $lane = $l } }
    if ($null -eq $lane -or $null -eq $lane.Work -or $null -eq $S.BuildClock) { return $null }
    $w = $lane.Work
    $data = $lane.Tasks[$lane.Index].Data
    if ($w.Total -le 0) {
        if ($w.DownloadsLeft -ge 0) { return '{0} of {1} parts downloaded' -f $w.Downloaded, ($w.Downloaded + $w.DownloadsLeft) }
        if ($w.Fetched -gt 0 -and $data.Lookups -gt 0) { return '{0} of {1} parts found' -f [Math]::Min($w.Fetched, $data.Lookups), $data.Lookups }
        return 'Getting ready'
    }
    $spec = $data.Tail
    $tail = if ($spec) { $spec.Count } else { 0 }
    if ($tail -and $w.Completed -ge $w.Total - $tail) { return 'The last parts take a few minutes' }
    '{0} of {1} parts built' -f $w.Completed, $w.Total
}
function Get-Overall {
    $sum = 0.0; $whole = 0.0
    foreach ($i in $StepList) { $sum += $StepShares[$i] * $S.Step[$i]; $whole += $StepShares[$i] }
    [Math]::Min(1.0, $sum / $whole)
}
function Get-CurrentStep { foreach ($i in $StepList) { if ($S.Step[$i] -lt 1) { return $i } }; $StepList[-1] }

# ---------------------------------------------------------------- the flow
function Start-Checks {
    Show-Screen 'checks' -Mode 'dormant' -Chips
    $S.CheckIndex = 0
    $S.CheckWork = $null
    for ($i = 0; $i -lt 4; $i++) { Set-Chip $i 'wait' }
    $S.Checking = $true
}
# One check per tick, so each tick mark appears as its real check finishes.
function Update-Checks {
    if (-not $S.Checking) { return }
    $i = $S.CheckIndex
    Set-Chip $i 'now'
    switch ($i) {
        0 {
            if (-not (Test-Windows)) { $S.Checking = $false; Show-Screen 'oldpc' -Mode 'dim' -Primary { Close-Setup }; return }
        }
        1 {
            $free = [Crucysian.Setup.Native]::FreeBytes($root)
            if ($free -lt $SetupFreeBytes) {
                $S.Checking = $false
                $drive = [IO.Path]::GetPathRoot($root).TrimEnd('\')
                Show-Screen 'space' -Mode 'dim' -Line ("Crucysian needs {0} GB free on drive {1}. You have {2:N1} GB." -f ($SetupFreeBytes / 1GB), $drive, ($free / 1GB)) -Primary { Start-Checks }
                return
            }
        }
        2 {
            if ($null -eq $S.CheckWork) {
                $urls = @(Get-NeededHosts)
                if ($urls.Count -eq 0) { break }
                $S.CheckWork = New-Object Crucysian.Setup.ReachWork(, [string[]]$urls)
                $S.CheckWork.Start()
                return
            }
            if (-not $S.CheckWork.Done) { return }
            $failed = [bool]$S.CheckWork.Error
            $S.CheckWork = $null
            if ($failed) { $S.Checking = $false; Show-Screen 'offline' -Mode 'dim' -Primary { Start-Checks }; return }
        }
        3 {
            $problem = Test-Folder
            if ($problem -eq 'move') { $S.Checking = $false; Show-Screen 'move' -Mode 'dim' -Line ("This folder can${Q}t hold your universe. We${Q}ll move it to {0}." -f (Get-MoveTarget)) -Primary { Move-Project }; Fail-Headless 'The folder needs a move.'; return }
            if ($problem -eq 'sac') { $S.Checking = $false; Show-Screen 'sac' -Mode 'dim' -Primary { Start-Process 'windowsdefender://appbrowser' } -Secondary { Start-Checks }; Fail-Headless 'Smart App Control is on.'; return }
        }
    }
    Set-Chip $i 'done'
    $S.CheckIndex++
    if ($S.CheckIndex -ge 4) { $S.Checking = $false; Start-Work }
}
function Test-ToolchainPresent {
    if (Test-Path -LiteralPath (Join-Path $root '_local\toolchain\cargo\bin\cargo.exe')) { return $true }
    [bool](Get-Command rustup.exe -ErrorAction SilentlyContinue)
}
function Get-NeededHosts {
    if (-not $Building) { return @() }
    $hosts = @()
    if (-not (Test-ToolchainPresent)) { $hosts += 'https://static.rust-lang.org/'; $hosts += 'https://github.com/' }
    if (-not (Test-Path -LiteralPath $P.Server) -or ($Builder.FromSource -and -not (Test-Path -LiteralPath $P.Builder))) { $hosts += 'https://index.crates.io/config.json'; $hosts += 'https://static.crates.io/' }
    $hosts | Select-Object -Unique
}
# 'ok', 'move' (OneDrive, too long, not writable, or a name the compiler cannot read) or 'sac'.
function Test-Folder {
    if (Test-Cloud $root) { return 'move' }
    if ($root.Length -gt 100) { return 'move' }
    try {
        $probe = Join-Path $P.Setup ("write-check-$PID.tmp")
        [IO.File]::WriteAllText($probe, 'ok'); Remove-Item -LiteralPath $probe -Force
    } catch { return 'move' }
    # MinGW's gcc and ld read paths through the ANSI code page, and gcc finds its own
    # libraries from its full (long) path, so an 8.3 short path does not help: a
    # name the code page cannot hold fails the first link (rehearsal, 4 Dec).
    if (-not [Crucysian.Setup.Native]::IsAnsi($root)) { return 'move' }
    # Files from a downloaded zip carry the web mark; remove it from our own files so
    # Start.bat and Play.bat never stop at a security prompt.
    Get-ChildItem -LiteralPath $root -File -Force -ErrorAction SilentlyContinue | Unblock-File -ErrorAction SilentlyContinue
    foreach ($folder in 'scripts', 'config', 'tools', 'crates', '.cargo', 'bin') {
        $path = Join-Path $root $folder
        if (Test-Path -LiteralPath $path) { Get-ChildItem -LiteralPath $path -Recurse -File -Force -ErrorAction SilentlyContinue | Where-Object { $_.FullName -notmatch '\\target\\' } | Unblock-File -ErrorAction SilentlyContinue }
    }
    if (Test-SmartAppControl) { return 'sac' }
    'ok'
}
# A plain folder the build tools can read: Crucysian in the user's profile, or on the
# Windows drive when the profile's own name is one the ANSI code page cannot hold.
function Get-MoveTarget {
    $base = Join-Path $env:USERPROFILE 'Crucysian'
    if (-not [Crucysian.Setup.Native]::IsAnsi($base)) { $base = Join-Path ([IO.Path]::GetPathRoot($env:SystemRoot)) 'Crucysian' }
    $target = $base; $n = 2
    while ((Test-Path -LiteralPath $target) -and @(Get-ChildItem -LiteralPath $target -Force).Count -gt 0) { $target = "$base-$n"; $n++ }
    $target
}
# Copies the project (source only) to that folder and reopens Setup there.
function Move-Project {
    $target = Get-MoveTarget
    New-Item -ItemType Directory -Force -Path $target | Out-Null
    foreach ($item in Get-ChildItem -LiteralPath $root -Force) {
        if ($item.Name -in 'target', '_local', 'runtime', 'Client', 'Client.partial', '.git') { continue }
        Copy-Item -LiteralPath $item.FullName -Destination $target -Recurse -Force
    }
    Start-Process -FilePath (Join-Path $target 'Setup.bat') -WorkingDirectory $target | Out-Null
    Close-Setup
}

function Start-Work {
    [Crucysian.Setup.Native]::KeepAwake($true)
    $S.BuildDone = $false; $S.ClientDone = $false
    # A copy with the ready-made programs builds nothing and needs no build tools.
    if (-not $Building) { $S.BuildDone = $true }
    elseif (-not $S.BuildStarted) {
        $S.BuildStarted = $true
        $bootstrap = New-Task -Step 1 -Name 'build tools' -Start {
            New-ProcessWork "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" ('-NoProfile -ExecutionPolicy Bypass -File ' + (Quote (Join-Path $root 'scripts\bootstrap.ps1'))) Events 0 @{ CRUCYSIAN_PROGRESS = '1' }
        } -Progress {
            param($w)
            if ($w.Step -ge 2) { Set-Step 1 1; Set-Step 2 $w.Fraction } elseif ($w.Step -eq 1) { Set-Step 1 $w.Fraction }
        } -Finish {
            param($w)
            Set-Step 1 1; Set-Step 2 1
            if ($w.ResultText -match 'CRUCYSIAN_TIDIED (\d+)') { $S.Tidied += [long]$Matches[1] }
        }
        $cargoEnv = @{ CARGO_TERM_PROGRESS_WHEN = 'always'; CARGO_TERM_PROGRESS_WIDTH = '100'; CARGO_TERM_COLOR = 'never' }
        if ([Crucysian.Setup.Native]::InstalledMemoryGb() -lt 8) { $cargoEnv.CARGO_BUILD_JOBS = '2' }
        # Build the programs individually as Start.bat does. A public source build
        # still uses its ready-made builder.
        $build = @($bootstrap)
        $serverFrom = if ($Builder.FromSource) { $BuilderBuildShare } else { 0.0 }
        $cargoStart = {
            param($d)
            if ($null -eq $S.BuildClock) { $S.BuildClock = [Diagnostics.Stopwatch]::StartNew() }
            New-ProcessWork "$env:SystemRoot\System32\cmd.exe" "/d /c call scripts\build.bat $($d.Package)" Cargo 0 $d.Env
        }
        $cargoFraction = { param($w, $d) Get-CargoFraction $w $d.Tail $d.Lookups }
        $lookups = Get-RegistryNameCount
        if ($Builder.FromSource) {
            $build += New-Task -Step 3 -From 0 -To $serverFrom -Name 'build crucysian-builder' -Data @{ Env = $cargoEnv; Package = 'crucysian-builder'; Tail = @(); Lookups = $lookups } -Start $cargoStart -Fraction $cargoFraction
        }
        $build += New-Task -Step 3 -From $serverFrom -To 0.79 -Name 'build crucysian-server' -Data @{ Env = $cargoEnv; Package = 'crucysian-server'; Tail = $ServerBuildTail; Lookups = $lookups } -Start $cargoStart -Fraction $cargoFraction
        $build += New-Task -Step 3 -From 0.79 -To 0.94 -Name 'build market server' -Data @{ Env = $cargoEnv; Package = 'crucysian-market-server'; Tail = @(); Lookups = $lookups } -Start $cargoStart -Fraction $cargoFraction
        $build += New-Task -Step 3 -From 0.94 -To 0.97 -Name 'build market seeder' -Data @{ Env = $cargoEnv; Package = 'crucysian-market-seed'; Tail = @(); Lookups = $lookups } -Start $cargoStart -Fraction $cargoFraction
        $build += New-Task -Step 3 -From 0.97 -To 1.0 -Name 'build pilot manager' -Data @{ Env = $cargoEnv; Package = 'crucysian-pilots'; Tail = @(); Lookups = $lookups } -Start $cargoStart -Fraction $cargoFraction
        [void](Start-Lane 'build' $build { $S.BuildDone = $true; Test-ReadyToConnect })
    }
    $found = Find-Client
    if ($found) { $S.ClientPath = $found; $S.ClientDone = $true; Show-Preparing; Test-ReadyToConnect }
    elseif ($headless) { Fail-Headless 'No client: pass -ClientPath.' }
    else { Show-Picker }
}
function Show-Preparing {
    $step = Get-CurrentStep
    Show-Screen 'preparing' -Mode 'charging' -Line $StepLines[$step] -Dots
}
function Show-Picker {
    $line = 'The download is 5 GB. You need {0} GB free.' -f ($ClientDownloadFreeBytes / 1GB)
    Show-Screen 'picker' -Mode 'dim' -Fine $line -Primary { Start-ClientDownload } -Secondary { Select-ClientFolder }
}
function Select-ClientFolder {
    $hwnd = (New-Object Windows.Interop.WindowInteropHelper $window).Handle
    $chosen = [Crucysian.Setup.Native]::PickFolder($hwnd, 'Choose your EVE Crucible folder')
    if (-not $chosen) { return }
    switch (Test-ClientFolder $chosen) {
        'ok' { $S.ClientPath = $chosen; $S.ClientDone = $true; Show-Preparing; Test-ReadyToConnect }
        default { Show-Screen 'wrong' -Mode 'dim' -Primary { Select-ClientFolder } -Secondary { Start-ClientDownload } }
    }
}
function Start-ClientDownload {
    $problem = Get-SpaceProblem
    if ($problem) { Show-Screen 'space' -Mode 'dim' -Line $problem -Primary { Show-Picker }; return }
    Start-ClientFetch { $S.ClientPath = $P.Client; $S.ClientDone = $true; Show-Preparing; Test-ReadyToConnect }
}

function Test-ReadyToConnect {
    if (-not ($S.BuildDone -and $S.ClientDone) -or $S.Connecting) { return }
    $S.Connecting = $true
    if (Test-EveRunning $S.ClientPath) { $S.Connecting = $false; Show-Screen 'eveopen' -Mode 'dim'; $S.WaitingForEve = $true; return }
    if (-not $Rehearse -and (Test-ServerRunning)) { $S.Connecting = $false; Show-Screen 'serveron' -Mode 'dim' -Primary { Test-ReadyToConnect }; return }
    Show-Preparing
    $check = New-Task -Step 4 -Part 0 -Parts 2 -Name 'check client' -Start {
        New-ProcessWork $P.Builder ('setup-check --progress --client ' + (Quote $S.ClientPath)) Events
    } -Finish {
        param($w)
        $result = Get-ResultJson $w
        if ($null -eq $result -or -not $result.client_valid) { throw $(if ($result -and $result.message) { [string]$result.message } else { 'We could not check your client.' }) }
        $S.ClientReady = [bool]$result.ready
    }
    # Preparation connects the client and, when Windows lacks it, adds the one DirectX 9
    # file the client needs. A rehearsal never changes the real client: it only makes
    # the server keys that preparation would make first.
    $prepare = New-Task -Step 4 -Part 1 -Parts 2 -Name 'prepare client' -Start {
        if ($S.ClientReady) { return $null }
        if ($Rehearse) { return New-ProcessWork $P.Builder 'setup-identity' None }
        New-ProcessWork $P.Builder ('setup-prepare --progress --client ' + (Quote $S.ClientPath)) Events
    }
    $universe = New-Task -Step 5 -From $UniverseSpans.Build[0] -To $UniverseSpans.Build[1] -Name 'universe build' -Start {
        New-ProcessWork $P.Builder 'universe --config config\default.toml --progress' Events
    }
    $serverCheck = New-Task -Step 5 -From $UniverseSpans.Check[0] -To $UniverseSpans.Check[1] -Name 'universe check' -Start {
        New-ProcessWork $P.Server '--config config\default.toml --check --json --progress' Events
    }
    $services = New-Task -Step 5 -From $UniverseSpans.Services[0] -To $UniverseSpans.Services[1] -Name 'universe services' -Start {
        New-ProcessWork $P.Server '--config config\default.toml --services-check' Startup $ServicesCheckStages
    }
    # A first setup makes its owner the game master straight away (the card that follows
    # can turn it off), so closing Setup at the card never leaves a universe without one.
    $settings = New-Task -Step 5 -From 1.0 -To 1.0 -Name 'universe settings' -Start {
        if (Test-Path -LiteralPath $P.State) { New-SettingsWork } else { New-SettingsWork @{ 'first-login-game-master' = $true } }
    } -Finish { param($w); $S.Settings = Get-ResultJson $w }
    [void](Start-Lane 'connect' @($check, $prepare, $universe, $serverCheck, $services, $settings) { Complete-Setup })
}
function Complete-Setup {
    [Crucysian.Setup.Native]::KeepAwake($false)
    if ($headless) { Start-MarketSeed; return }
    if ($null -eq $S.Settings) { Show-Screen 'failed' -Mode 'dim' -Line $T.settings.NotRead -Primary { Restart-Setup }; return }
    Show-Settings 'first'
}
function Finish-Setup {
    $state = [ordered]@{ complete = $true; completed_utc = [DateTime]::UtcNow.ToString('o'); client = $S.ClientPath; tidied_bytes = $S.Tidied; seconds = [Math]::Round($S.Started.Elapsed.TotalSeconds) }
    $temp = "$($P.State).tmp"
    [IO.File]::WriteAllText($temp, ($state | ConvertTo-Json), (New-Object Text.UTF8Encoding($false)))
    Move-Item -LiteralPath $temp -Destination $P.State -Force
    Show-Ready
    Finish-Headless 0
}
function Start-MarketSeed {
    if (-not $headless -and (Test-ServerRunning)) {
        Show-Screen 'serveron' -Mode 'dim' -Primary { Start-MarketSeed }
        return
    }
    [Crucysian.Setup.Native]::KeepAwake($true)
    foreach ($step in $StepList) { if ($step -lt 6) { Set-Step $step 1 } }
    Show-Preparing
    $seed = New-Task -Step 6 -Name 'seed market' -Start {
        New-ProcessWork $P.MarketSeed 'seed --progress' Events
    } -Finish {
        param($w)
        $result = Get-ResultJson $w
        if ($null -eq $result -or -not $result.ready) { throw 'The market seed could not be completed.' }
    }
    [void](Start-Lane 'market' @($seed) { [Crucysian.Setup.Native]::KeepAwake($false); Finish-Setup })
}
function Show-Ready([string]$Key = 'ready') {
    if ($Key -eq 'ready' -and $S.Settings.lan) { Show-Screen 'readylan' -Mode 'open' -Primary { Start-Play } -Secondary { Show-ClientSetup }; return }
    $fine = if ($S.Tidied -gt 100MB) { 'We tidied up {0:N1} GB of setup files.' -f ($S.Tidied / 1e9) } else { $null }
    Show-Screen $Key -Mode 'open' -Fine $fine -Primary { Start-Play }
}

function Show-Failure($Task, $Work) {
    Stop-AllWork
    $S.Connecting = $false
    $message = [string]$Work.Error
    $key = Get-DownloadProblem $Work
    if ($key) {
        Show-Screen $key -Mode 'dim' -Primary { Start-ClientDownload }
        Finish-Headless 1
        return
    }
    if ($message -match 'Close this EVE client') { Show-Screen 'eveopen' -Mode 'dim'; $S.WaitingForEve = $true; return }
    if ($message -match 'not a stock|untouched|Select a stock|changed since setup') { Show-Screen 'changed' -Mode 'dim' -Primary { Start-ClientDownload } -Secondary { Select-ClientFolder }; return }
    if ($Task.Name -in 'let other PCs in', 'build client setup', 'make client setup') {
        Show-Screen 'lanfailed' -Mode 'dim' -Line (Get-PlainSentence $message) -Primary { Start-Lan } -Secondary { if ($S.RunMarketSeed) { $S.RunMarketSeed = $false; Start-MarketSeed } else { Show-AllSet } }
        return
    }
    $fine = $null
    if ($Dev -and $Work -is [Crucysian.Setup.ProcessWork]) { $fine = ($Work.Tail | Select-Object -Last 4) -join "`n" }
    $retry = if ($Task.Name -eq 'seed market') { { Start-MarketSeed } } else { { Restart-Setup } }
    Show-Screen 'failed' -Mode 'dim' -Line (Get-PlainSentence $message) -Fine $fine -Primary $retry
    Finish-Headless 1
}
function Restart-Setup {
    Stop-AllWork
    $S.BuildStarted = $false; $S.Connecting = $false; $S.Downloading = $false; $S.BuildClock = $null
    Start-Checks
}

# ---------------------------------------------------------------- already set up
function Test-AlreadySetUp {
    foreach ($program in $P.Builder, $P.Server, $P.MarketServer, $P.MarketSeed) { if (-not (Test-Path -LiteralPath $program)) { return $false } }
    $database = Resolve-ProjectPath (Get-TomlValue 'runtime' 'database')
    if (-not $database -or -not (Test-Path -LiteralPath $database)) { return $false }
    if (@(Get-CatalogFiles | Where-Object { -not (Test-Path -LiteralPath $_) }).Count -gt 0) { return $false }
    $client = Resolve-ProjectPath (Get-TomlValue 'client' 'path')
    if ((Test-ClientFolder $client) -ne 'ok') { return $false }
    $S.ClientPath = $client
    return $true
}
function Show-AllSet { Show-Screen 'allset' -Mode 'open' -Primary { Start-Play } -Secondary { Open-Settings } }
# A quiet second look while "You're all set" is on screen.
function Start-QuietCheck {
    $task = New-Task -Step 0 -Name 'quiet check' -Start { New-ProcessWork $P.Builder 'setup-check' None } -Finish {
        param($w)
        $result = Get-ResultJson $w
        if ($null -ne $result -and $result.client_valid -and $result.ready) { return }
        Show-Screen 'fix' -Mode 'dim' -Line 'Your EVE client needs to be connected again.' -Primary { Restart-Setup }
    }
    $marketCheck = New-Task -Step 0 -Name 'market check' -Start { New-ProcessWork $P.MarketSeed 'check' None } -Finish {
        param($w)
        if ($S.Screen -ne 'allset') { return }
        $result = Get-ResultJson $w
        if ($null -ne $result -and $result.ready) { $UI.Primary.IsEnabled = $true; return }
        $S.MarketNeedsSetup = $true
        if ($null -ne $S.Settings) { Show-Settings 'first' }
        else { $S.SettingsWanted = $true; if ($null -eq $S.SettingsWork) { Start-SettingsRead } }
    }
    [void](Start-Lane 'quiet' @($task, $marketCheck) { })
}

# ---------------------------------------------------------------- your universe (settings)
# The builder reads and writes them (setup-settings, into local.toml); Setup only shows
# them. Development mode overrides the other two, so what the player chose for those is
# kept apart ($S.Chosen) and comes back when development mode is turned off.
function New-SettingsWork([hashtable]$Change = @{}) {
    $arguments = 'setup-settings'
    foreach ($name in 'lan', 'dev-mode', 'game-time', 'first-login-game-master', 'auto-replenish') {
        if ($Change.ContainsKey($name)) { $arguments += ' --{0} {1}' -f $name, $(if ($Change[$name]) { 'true' } else { 'false' }) }
    }
    if ($Change.ContainsKey('seed')) { $arguments += ' --seed ' + $Change.seed }
    New-ProcessWork $P.Builder $arguments None
}
# A read or save runs beside the window; a quick timer picks its result up the moment
# it finishes and stops itself.
function Start-SettingsWork([string]$Action, [hashtable]$Change = @{}) {
    $S.SettingsAction = $Action
    $S.SettingsWork = New-SettingsWork $Change
    $S.SettingsWork.Start()
    $UI.SettingsTimer.Start()
}
# Read once "You're all set" is up, so the card opens at once when asked for.
function Start-SettingsRead { Start-SettingsWork 'read' }
function Open-Settings {
    $S.SettingsAsked = [Diagnostics.Stopwatch]::StartNew()
    if ($null -ne $S.Settings) { Show-Settings 'later'; return }
    $S.SettingsWanted = $true
    if ($null -eq $S.SettingsWork) { Start-SettingsRead }
}
function Show-Settings([string]$Mode) {
    $S.SettingsMode = $Mode
    $S.SettingsWanted = $false
    $c = $T.settings
    $UI.SettingsSave.Content = $c.First
    $UI.PilotSave.Content = if ($Mode -eq 'first') { $c.First } else { $c.Save }
    [Windows.Automation.AutomationProperties]::SetName($UI.SettingsSave, [string]$UI.SettingsSave.Content)
    [Windows.Automation.AutomationProperties]::SetName($UI.PilotSave, [string]$UI.PilotSave.Content)
    $UI.SettingsCancel.Visibility = if ($Mode -eq 'first') { 'Collapsed' } else { 'Visible' }
    $UI.PilotCancel.Visibility = $UI.SettingsCancel.Visibility
    # A late market check can turn an already open card into a first setup.
    # Keep the current page and every unsaved choice in that case.
    if ($UI.Settings.Visibility -eq 'Visible') {
        if ($Mode -eq 'first') { $S.RunMarketSeed = $true; Set-GateMode 'dormant' }
        Update-PilotRow -Now
        return
    }
    $current = $S.Settings
    $dev = [bool]$current.dev_mode
    # With development mode on, game time is off by the mode; the player's own choice for
    # it is the normal default until they make one.
    $S.Chosen = @{ Gm = [bool]$current.first_login_game_master; Time = $(if ($dev) { $true } else { [bool]$current.game_time }); Lan = [bool]$current.lan }
    $S.ApplyingSwitches = $true
    try { $UI.SwitchDev.IsChecked = $dev } finally { $S.ApplyingSwitches = $false }
    $UI.MarketNpc.IsChecked = $current.seed -ne 'every-item'
    $UI.MarketEveryItem.IsChecked = $current.seed -eq 'every-item'
    $UI.MarketReplenish.IsChecked = [bool]$current.auto_replenish
    Start-PilotRead
    Update-Switches -Now
    Set-SettingsBusy $false
    Set-SettingsFine $(if ($Mode -ne 'first' -and (Test-ServerRunning)) { $c.Running } else { $null })
    # The card takes Enter, and the words behind it step back. After a first setup the
    # finished dial fades and the gate rests until the Ready moment lights it.
    $UI.Primary.IsDefault = $false; $UI.SettingsSave.IsDefault = $true
    $UI.Copy.Visibility = 'Hidden'
    if ($Mode -eq 'first') { Set-GateMode 'dormant' }
    $UI.Settings.Visibility = 'Visible'
    if ($motion) { $UI.Settings.BeginAnimation([Windows.UIElement]::OpacityProperty, (New-Animation 1 0.25 -From 0 -Ease)) }
    if ($window.IsVisible) { [void]$UI.SettingsSave.Focus() }
    if ($S.SettingsAsked) { Write-SetupLog ('settings card shown {0:N1} ms after it was asked for' -f $S.SettingsAsked.Elapsed.TotalMilliseconds); $S.SettingsAsked = $null }
}
function Set-SettingsFine([AllowNull()][string]$Text) {
    $UI.SettingsFine.Text = [string]$Text
    $UI.PilotFine.Text = [string]$Text
    $UI.SettingsFine.Visibility = if ($Text) { 'Visible' } else { 'Collapsed' }
}
# Every switch and note from the current choices; -Now skips the slide (opening the card).
function Update-Switches([switch]$Now) {
    $c = $T.settings
    $dev = [bool]$UI.SwitchDev.IsChecked
    $S.ApplyingSwitches = $true
    try {
        $UI.SwitchGm.IsChecked = $dev -or $S.Chosen.Gm
        $UI.SwitchTime.IsChecked = (-not $dev) -and $S.Chosen.Time
        $UI.SwitchLan.IsChecked = (-not $dev) -and $S.Chosen.Lan
    } finally { $S.ApplyingSwitches = $false }
    $UI.SwitchGm.IsEnabled = -not $dev
    $UI.SwitchTime.IsEnabled = -not $dev
    $UI.SwitchLan.IsEnabled = -not $dev
    $UI.SwitchGmNote.Text = if ($dev) { $c.GmDev } elseif ($S.Chosen.Gm) { $c.GmOn } else { $c.GmOff }
    $UI.SwitchTimeNote.Text = if ($dev) { $c.TimeDev } elseif ($S.Chosen.Time) { $c.TimeOn -f $S.Settings.trial_days } else { $c.TimeOff }
    $UI.SwitchLanNote.Text = if ($dev) { $c.LanDev } elseif ($S.Chosen.Lan) { $c.LanOn } else { $c.LanOff }
    foreach ($box in $UI.SwitchLan, $UI.SwitchGm, $UI.SwitchTime, $UI.SwitchDev, $UI.MarketReplenish) { Set-Switch $box -Now:$Now }
    Update-PilotRow -Now:$Now
}
# The player flipped a switch (mouse, keyboard or Narrator); Setup's own changes pass.
function Use-SwitchChange($Box) {
    if ($S.ApplyingSwitches) { return }
    if ($Box -eq $UI.SwitchGm) { $S.Chosen.Gm = [bool]$Box.IsChecked }
    elseif ($Box -eq $UI.SwitchTime) { $S.Chosen.Time = [bool]$Box.IsChecked }
    elseif ($Box -eq $UI.SwitchLan) { $S.Chosen.Lan = [bool]$Box.IsChecked }
    Update-Switches
}
# The thumb slides across and the track lights; at once with reduced motion.
function Set-Switch($Box, [switch]$Now, [double]$Travel = $SwitchTravel) {
    [void]$Box.ApplyTemplate()
    $on = [bool]$Box.IsChecked
    $slide = $Box.Template.FindName('Slide', $Box)
    $lit = $Box.Template.FindName('Lit', $Box)
    $x = [Windows.Media.TranslateTransform]::XProperty
    $opacity = [Windows.UIElement]::OpacityProperty
    if ($Now) {
        $slide.BeginAnimation($x, $null); $slide.X = $(if ($on) { $Travel } else { 0 })
        $lit.BeginAnimation($opacity, $null); $lit.Opacity = $(if ($on) { 1 } else { 0 })
        return
    }
    Set-Animated $slide $x $(if ($on) { $Travel } else { 0 }) 0.22
    Set-Animated $lit $opacity $(if ($on) { 1 } else { 0 }) 0.22
}
function Set-SettingsBusy([bool]$Busy) {
    $S.SettingsBusy = $Busy
    $UI.SettingsSave.IsEnabled = -not $Busy
    $UI.SettingsCancel.IsEnabled = -not $Busy
    $UI.UniverseChoices.IsEnabled = -not $Busy
    $UI.PilotOptions.IsEnabled = -not $Busy
    $UI.PilotBack.IsEnabled = -not $Busy
    $UI.PilotSave.IsEnabled = -not $Busy
    $UI.PilotCancel.IsEnabled = -not $Busy
}
function Finish-SettingsSave {
    if ($S.PilotRequest) {
        # The builder has finished. Retain the need for seeding even if the
        # manager fails and the user saves the same market choice again.
        $S.PendingSeed = $S.RunMarketSeed
        Set-SettingsFine 'Saving bot settings...'
        Start-PilotJob 'configure'
        return
    }
    Set-SettingsBusy $false
    Close-Settings -Saved
}
function Save-Settings {
    if ($null -ne $S.SettingsWork -or $S.SettingsBusy -or $S.SettingsPage -ne 'PilotChoicePage') { return }
    if (-not (Confirm-PilotDraft)) { return }
    $want = @{ 'lan' = [bool]$UI.SwitchLan.IsChecked; 'dev-mode' = [bool]$UI.SwitchDev.IsChecked; 'game-time' = [bool]$UI.SwitchTime.IsChecked; 'first-login-game-master' = [bool]$S.Chosen.Gm }
    $want.seed = if ($UI.MarketEveryItem.IsChecked) { 'every-item' } else { 'npc' }
    $want['auto-replenish'] = [bool]$UI.MarketReplenish.IsChecked
    $current = $S.Settings
    $S.RunMarketSeed = $S.SettingsMode -eq 'first' -or $want.seed -ne $current.seed -or $S.PendingSeed
    Set-SettingsBusy $true
    if ($want['lan'] -eq [bool]$current.lan -and $want['dev-mode'] -eq [bool]$current.dev_mode -and $want['game-time'] -eq [bool]$current.game_time -and $want['first-login-game-master'] -eq [bool]$current.first_login_game_master -and $want.seed -eq $current.seed -and $want['auto-replenish'] -eq [bool]$current.auto_replenish) { Finish-SettingsSave; return }
    $S.SettingsSaving = [Diagnostics.Stopwatch]::StartNew()
    Start-SettingsWork 'save' $want
}
function Close-Settings([switch]$Saved) {
    if ($S.SettingsBusy) { return }
    if ($S.SettingsMode -eq 'first' -and -not $Saved) { return }
    if ($Saved) { $S.PendingSeed = $false }
    Clear-PilotDraft
    $UI.Settings.Visibility = 'Collapsed'
    $UI.SettingsSave.IsDefault = $false; $UI.Primary.IsDefault = $true
    $UI.Copy.Visibility = 'Visible'
    if ($Saved -and $S.Settings.lan) { Start-Lan; return }
    if ($Saved -and $S.RunMarketSeed) { $S.RunMarketSeed = $false; Start-MarketSeed; return }
    if ($UI.Primary.Visibility -eq 'Visible') { [void]$UI.Primary.Focus() }
}
# A read or save that has finished: its result on the card (or the error, plainly).
function Update-Settings {
    $w = $S.SettingsWork
    if ($null -eq $w -or -not $w.Done) { return }
    $S.SettingsWork = $null
    $result = if ($w.Error) { $null } else { Get-ResultJson $w }
    if ($null -eq $result) { Write-SetupLog ("settings {0} failed: {1}; {2}" -f $S.SettingsAction, $w.Error, (($w.Tail | Select-Object -Last 3) -join ' | ')) }
    if ($S.SettingsAction -eq 'read') {
        if ($null -ne $result) { $S.Settings = $result; if ($S.SettingsWanted) { Show-Settings $(if ($S.MarketNeedsSetup) { 'first' } else { 'later' }) } }
        elseif ($S.SettingsWanted) { $S.SettingsWanted = $false; $UI.Fine.Text = $T.settings.NotRead; $UI.Fine.Visibility = 'Visible' }
        return
    }
    if ($null -eq $result) {
        $S.PilotRequest = $null
        Set-SettingsBusy $false
        Set-SettingsFine $(if ([string]$w.Error -match 'loopback') { $T.settings.LoopbackOnly } else { $T.settings.NotSaved })
        return
    }
    $S.Settings = $result
    Write-SetupLog ("settings saved in {0:N0} ms: development mode {1}, game time {2}, first login game master {3}" -f $S.SettingsSaving.Elapsed.TotalMilliseconds, $result.dev_mode, $result.game_time, $result.first_login_game_master)
    Finish-SettingsSave
}

# ---------------------------------------------------------------- LAN
# With LAN on: Windows is asked once to let other PCs in, and the ClientSETUP folder
# they need is made, every time the settings are saved, so it is never out of date.
function Start-Lan {
    Show-Screen 'lan' -Mode 'dormant'
    $powershell = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
    $script = '-NoProfile -ExecutionPolicy Bypass -File '
    $allow = New-Task -Step 0 -Name 'let other PCs in' -Data @{ File = $powershell; Arguments = $script + (Quote (Join-Path $PSScriptRoot 'Firewall.ps1')) + ' -Server ' + (Quote $P.Server) } -Start {
        param($d)
        New-ProcessWork $d.File $d.Arguments None
    }
    $tasks = @($allow)
    if ($LanClient.FromSource) {
        $tasks += New-Task -Step 0 -Name 'build client setup' -Start {
            New-ProcessWork "$env:SystemRoot\System32\cmd.exe" '/d /c call scripts\build.bat crucysian-client' Cargo
        }
    }
    $tasks += New-Task -Step 0 -Name 'make client setup' -Data @{ File = $powershell; Arguments = $script + (Quote (Join-Path $PSScriptRoot 'Package.ps1')) + ' -Program ' + (Quote $P.LanClient) + ' -To ' + (Quote $P.ClientSetup) } -Start {
        param($d)
        New-ProcessWork $d.File $d.Arguments None
    }
    [void](Start-Lane 'lan' $tasks { Complete-Lan })
}
function Complete-Lan {
    if ($S.RunMarketSeed) { $S.RunMarketSeed = $false; Start-MarketSeed; return }
    Show-Screen 'lanready' -Mode 'dormant' -Fine $(if (Test-ServerRunning) { $T.lanready.Restart } else { $null }) -Primary { Show-ClientSetup } -Secondary { Show-AllSet }
}
function Show-ClientSetup { Start-Process explorer.exe -ArgumentList ('/select,' + (Quote $P.ClientSetup)) }

# ---------------------------------------------------------------- play
function Start-Play {
    $S.SettingsWanted = $false
    $S.PlayStarted = [DateTime]::UtcNow
    $S.ServerLaunched = $false
    Show-Screen 'opening' -Mode 'open'
    $S.Playing = $true
}
function Update-Play {
    if (-not $S.Playing) { return }
    if ($S.LaunchWork) {
        if (-not $S.LaunchWork.Done) { return }
        $S.Playing = $false
        if ($S.LaunchWork.Error) { Show-Screen 'failed' -Mode 'dim' -Line (Get-PlainSentence $S.LaunchWork.Error) -Primary { Start-Play }; $S.LaunchWork = $null; return }
        Close-Setup
        return
    }
    if (Test-ServerRunning) {
        Set-Line 'Opening EVE'
        $S.LaunchWork = New-ProcessWork $P.Builder 'launch-client' None
        $S.LaunchWork.Start()
        return
    }
    if (-not $S.ServerLaunched) {
        $S.ServerLaunched = $true
        Start-Process -FilePath (Join-Path $root 'Start.bat') -WorkingDirectory $root | Out-Null
    }
    if (([DateTime]::UtcNow - $S.PlayStarted).TotalMinutes -gt 15) {
        $S.Playing = $false
        Show-Screen 'failed' -Mode 'dim' -Line 'Your server did not start. Check its window, then try again.' -Primary { Start-Play }
    }
}

# ---------------------------------------------------------------- headless (rehearsal) endings
function Fail-Headless([string]$Message) { if ($headless) { Write-SetupLog "FAILED: $Message"; $S.ExitCode = 1; $S.Finished = $true } }
function Finish-Headless([int]$Code) {
    if (-not $headless) { return }
    Write-SetupLog ("finished with code {0}; steps {1}" -f $Code, (($S.Step.GetEnumerator() | Sort-Object Name | ForEach-Object { '{0}={1:N2}' -f $_.Name, $_.Value }) -join ' '))
    $S.ExitCode = $Code; $S.Finished = $true
}

# =============================================================================== the window
# How far a switch's thumb travels: its 51 px track, less the 27 px thumb and 2 px each side.
$SwitchTravel = 20
# The fine line under the dial while the server builds: what is finished and a real
# clock, so a long part is plainly still working. Never a guess at the time left.
function Set-Activity([AllowNull()][string]$Activity, [double]$Seconds) {
    if ($headless) { if ($Activity -ne $S.LastActivity) { if ($Activity) { Write-SetupLog "activity: $Activity" }; $S.LastActivity = $Activity }; return }
    $text = if ($Activity) { '{0}  {1}  {2}:{3:00}' -f $Activity, [char]0x00B7, [int][Math]::Floor($Seconds / 60), [int][Math]::Floor($Seconds % 60) } else { '' }
    if ($UI.Fine.Text -ceq $text) { return }
    $UI.Fine.Text = $text
    $UI.Fine.Visibility = if ($text) { 'Visible' } else { 'Collapsed' }
}
# The shared window, with Your universe's card on it.
function New-SetupWindow {
    $w = New-GateWindow $WindowTitle
    foreach ($name in 'SwitchLan', 'SwitchLanTitle', 'SwitchLanNote', 'Settings', 'SettingsTitle', 'SettingsLine', 'SettingsFine', 'SettingsSave', 'SettingsCancel', 'SwitchGm', 'SwitchGmTitle', 'SwitchGmNote',
        'SwitchTime', 'SwitchTimeTitle', 'SwitchTimeNote', 'SwitchDev', 'SwitchDevTitle', 'SwitchDevNote',
        'MarketNpc', 'MarketEveryItem', 'MarketReplenish') {
        $UI[$name] = $w.FindName($name)
    }
    $c = $T.settings
    $UI.SettingsTitle.Text = $c.Title; $UI.SettingsLine.Text = $c.Line; $UI.SettingsCancel.Content = $c.Cancel
    foreach ($row in @(@('Lan', $c.Lan), @('Gm', $c.Gm), @('Time', $c.Time), @('Dev', $c.Dev))) {
        $UI["Switch$($row[0])Title"].Text = $row[1]
        [Windows.Automation.AutomationProperties]::SetName($UI["Switch$($row[0])"], $row[1])
    }
    $UI.SwitchDevNote.Text = $c.DevNote
    Initialize-PilotControls $w
    $UI.SettingsTimer = New-Object Windows.Threading.DispatcherTimer
    $UI.SettingsTimer.Interval = [TimeSpan]::FromMilliseconds(15)
    $UI.SettingsTimer.Add_Tick({
        try { Update-Settings; Update-PilotJob }
        catch {
            Write-SetupLog 'Unexpected settings error.'
            $S.SettingsWork = $null; $S.PilotRequest = $null
            Stop-PilotJob
            Set-SettingsBusy $false
            Set-SettingsFine $T.settings.NotSaved
        }
        if ($null -eq $S.SettingsWork -and $null -eq $S.PilotJob) { $UI.SettingsTimer.Stop() }
    })
    $w
}

# =============================================================================== render mode
if ($RenderTo) {
    $window = New-SetupWindow
    $frame = New-RenderFrame
    function Reset-Scene { $S.Mode = ''; $S.Dial = 0; $UI.DialValue.Value = 0; $UI.Ring.Visibility = 'Hidden'; foreach ($k in 1..5) { $S.Step[$k] = 0 } }
    $noop = { }
    Reset-Scene; Show-Screen 'welcome' -Mode 'dormant' -Primary $noop; Save-Frame 'welcome'
    Reset-Scene; Show-Screen 'checks' -Mode 'dormant' -Chips; Set-Chip 0 'done'; Set-Chip 1 'done'; Set-Chip 2 'now'; Set-Chip 3 'wait'; Save-Frame 'checks'
    Reset-Scene; Show-Screen 'picker' -Mode 'dim' -Fine 'The download is 5 GB. You need 20 GB free.' -Primary $noop -Secondary $noop; Save-Frame 'picker'
    Reset-Scene; $S.Downloading = $true; Show-Screen 'download' -Mode 'charging' -Line ('2.9 GB of 5.0 GB  {0}  12.4 MB/s' -f [char]0x00B7); Set-Dial 0.59; $UI.DialValue.Value = 0.59; Save-Frame 'download'
    # As this copy would show it: a source copy mid-build, a ready-made copy mid-universe.
    if ($Building) {
        Reset-Scene; $S.Step[1] = 1; $S.Step[2] = 1; $S.Step[3] = 0.6; Show-Screen 'preparing' -Mode 'charging' -Line $StepLines[3] -Dots; Set-Dial 0.52; $UI.DialValue.Value = 0.52; Set-Activity '142 of 191 parts built' 84; Save-Frame 'preparing'
        Set-Activity 'The last parts take a few minutes' 192; Save-Frame 'preparing-tail'
    } else {
        Reset-Scene; $S.Step[4] = 1; $S.Step[5] = 0.65; Show-Screen 'preparing' -Mode 'charging' -Line $StepLines[5] -Dots; Set-Dial (Get-Overall); $UI.DialValue.Value = Get-Overall; Save-Frame 'preparing'
    }
    Reset-Scene; Show-Screen 'offline' -Mode 'dim' -Primary $noop; Save-Frame 'problem'
    # The Ready moment, halfway: the wave leaving the aperture and the bloom rising.
    Reset-Scene; Show-Screen 'ready' -Mode 'open' -Fine 'We tidied up 0.3 GB of setup files.' -Primary $noop
    $UI.GateCore.Opacity = 0.85; $UI.CoreScale.ScaleX = $UI.CoreScale.ScaleY = 0.95; $UI.CoreGlow.Opacity = 0.75; $UI.GlowScale.ScaleX = $UI.GlowScale.ScaleY = 0.85
    $UI.Shockwave.Opacity = 0.45; $UI.ShockScale.ScaleX = $UI.ShockScale.ScaleY = 1.9; $UI.Limb.Opacity = 0.8; $UI.Copy.Opacity = 0.25; $UI.CopyShift.Y = 6
    Save-Frame 'ready-moment'
    $UI.GateCore.Opacity = 1; $UI.CoreScale.ScaleX = $UI.CoreScale.ScaleY = 1; $UI.CoreGlow.Opacity = 0.9; $UI.GlowScale.ScaleX = $UI.GlowScale.ScaleY = 1
    $UI.Shockwave.Opacity = 0; $UI.Limb.Opacity = 1; $UI.Copy.Opacity = 1; $UI.CopyShift.Y = 0
    Save-Frame 'ready'
    Reset-Scene; Show-Screen 'allset' -Mode 'open' -Primary $noop -Secondary $noop; $UI.GateCore.Opacity = 1; $UI.CoreGlow.Opacity = 0.9; $UI.Limb.Opacity = 1; Save-Frame 'allset'
    # Your universe: as a first setup shows it (the gate resting behind it), with
    # development mode on, and from "You're all set" while the server runs.
    $S.Settings = [pscustomobject]@{ lan = $false; dev_mode = $false; game_time = $true; first_login_game_master = $true; trial_days = 14 }
    Reset-Scene; $S.Step[4] = 1; $S.Step[5] = 1; Show-Screen 'preparing' -Mode 'charging' -Line $StepLines[5] -Dots; Set-Dial 1; $UI.DialValue.Value = 1
    Show-Settings 'first'; Save-Frame 'settings'
    $UI.SwitchDev.IsChecked = $true; Update-Switches -Now; Save-Frame 'settings-dev'
    $UI.SwitchDev.IsChecked = $false; Update-Switches -Now; $S.SettingsMode = 'later'; Close-Settings
    Reset-Scene; Show-Screen 'allset' -Mode 'open' -Primary $noop -Secondary $noop; $UI.GateCore.Opacity = 1; $UI.CoreGlow.Opacity = 0.9; $UI.Limb.Opacity = 1
    Reset-Scene; Show-Screen 'lanready' -Mode 'dormant' -Fine $T.lanready.Restart -Primary $noop -Secondary $noop; Save-Frame 'lan'
    Reset-Scene; Show-Screen 'allset' -Mode 'open' -Primary $noop -Secondary $noop; $UI.GateCore.Opacity = 1; $UI.CoreGlow.Opacity = 0.9; $UI.Limb.Opacity = 1
    $S.Chosen = $null; $S.Settings = [pscustomobject]@{ lan = $true; dev_mode = $false; game_time = $false; first_login_game_master = $false; trial_days = 14 }
    Show-Settings 'later'; Set-SettingsFine $T.settings.Running; Save-Frame 'settings-later'
    Close-Settings
    Reset-Scene; $UI.GateCore.Opacity = 0; $UI.CoreGlow.Opacity = 0; $UI.Limb.Opacity = 0.55; $S.Step[1] = 1; $S.Step[2] = 0.4; Show-Screen 'preparing' -Mode 'charging' -Line $StepLines[2] -Dots; Set-Dial 0.28; $UI.DialValue.Value = 0.28
    $UI.Sheet.Visibility = 'Visible'; $UI.SheetLine.Text = $T.stop.Line; Save-Frame 'stop'
    exit 0
}

# =============================================================================== run
$mutex = New-SingleInstance 'CrucysianSetup'

$timer = New-Object Windows.Threading.DispatcherTimer
$timer.Interval = [TimeSpan]::FromMilliseconds(100)
$timer.Add_Tick({
    try {
        Update-Checks
        Update-Lanes
        Update-DownloadScreen
        Update-Play
        if ($S.WaitingForEve -and -not (Test-EveRunning $S.ClientPath)) { $S.WaitingForEve = $false; Test-ReadyToConnect }
        if ($S.Screen -eq 'preparing') {
            Set-Dial (Get-Overall)
            $line = $StepLines[(Get-CurrentStep)]
            if (-not $headless -and $UI.Line.Text -ne $line) { Set-Line $line } elseif ($headless) { Set-Line $line }
            $activity = if ((Get-CurrentStep) -eq 3) { Get-BuildActivity } else { $null }
            Set-Activity $activity $(if ($S.BuildClock) { $S.BuildClock.Elapsed.TotalSeconds } else { 0 })
            Update-Dots
        }
        if ($headless) {
            if ($S.Started.ElapsedMilliseconds - $S.LastLog -ge 5000) {
                $S.LastLog = $S.Started.ElapsedMilliseconds
                Write-SetupLog ('progress {0:P1} | steps {1}' -f (Get-Overall), (($S.Step.GetEnumerator() | Sort-Object Name | ForEach-Object { '{0}={1:N3}' -f $_.Name, $_.Value }) -join ' '))
            }
            if ($S.Finished) { $timer.Stop(); [Windows.Threading.Dispatcher]::CurrentDispatcher.InvokeShutdown() }
        }
    } catch {
        Write-SetupLog ("unexpected: " + ($_ | Out-String))
        if ($headless) { $S.ExitCode = 1; $S.Finished = $true; $timer.Stop(); [Windows.Threading.Dispatcher]::CurrentDispatcher.InvokeShutdown(); return }
        Stop-AllWork
        Show-Screen 'failed' -Mode 'dim' -Line 'Something interrupted setup. Try again.' -Primary { Restart-Setup }
    }
})

if ($headless) {
    Write-SetupLog "rehearsal in $root"
    Start-Checks
    $timer.Start()
    [Windows.Threading.Dispatcher]::Run()
    Stop-AllWork
    $mutex.ReleaseMutex(); $mutex.Dispose()
    exit $S.ExitCode
}

$window = New-SetupWindow
Connect-GateWindow -OnEscape {
    if ($S.SettingsPage -eq 'PilotPage') { Close-PilotPage; return $true }
    if ($S.SettingsPage -eq 'PilotChoicePage') { Close-PilotChoice; return $true }
    if ($UI.Settings.Visibility -eq 'Visible') { Close-Settings; return $true }
}
# Checked/Unchecked rather than Click: Narrator and keyboard toggles raise these too.
foreach ($box in $UI.SwitchLan, $UI.SwitchGm, $UI.SwitchTime, $UI.SwitchDev, $UI.MarketReplenish) {
    $box.Add_Checked({ param($sender) Use-SwitchChange $sender })
    $box.Add_Unchecked({ param($sender) Use-SwitchChange $sender })
}
$UI.SettingsSave.Add_Click({ Open-PilotChoice })
$UI.SettingsCancel.Add_Click({ Close-Settings })
$window.Add_StateChanged({ Update-PilotPresence })
$window.Add_Closing({ if ($S.PilotJob.Action -eq 'configure') { $_.Cancel = $true } })
$window.Add_Closed({ $timer.Stop(); $UI.SettingsTimer.Stop(); Clear-PilotDraft; Stop-Ambience; Stop-AllWork })
$window.Add_ContentRendered({
    $S.FirstFrameMs = ([DateTime]::Now - [Diagnostics.Process]::GetCurrentProcess().StartTime).TotalMilliseconds
    Write-SetupLog ("first frame {0:N0} ms after the process started" -f $S.FirstFrameMs)
    Start-Ambience
    if ($MeasureIdle) {
        # Idle CPU: wait for the first screen to settle, then measure 60 s of twinkling.
        $S.Measure = @{ Begin = [DateTime]::UtcNow.AddSeconds(5); Cpu = $null }
        $measureTimer = New-Object Windows.Threading.DispatcherTimer
        $measureTimer.Interval = [TimeSpan]::FromSeconds(1)
        $measureTimer.Add_Tick({
            $me = [Diagnostics.Process]::GetCurrentProcess()
            if ($null -eq $S.Measure.Cpu) { if ([DateTime]::UtcNow -ge $S.Measure.Begin) { $S.Measure.Cpu = $me.TotalProcessorTime; $S.Measure.At = [DateTime]::UtcNow } ; return }
            $elapsed = ([DateTime]::UtcNow - $S.Measure.At).TotalSeconds
            if ($elapsed -lt 60) { return }
            $used = ($me.TotalProcessorTime - $S.Measure.Cpu).TotalSeconds
            $result = [ordered]@{ first_frame_ms = [Math]::Round($S.FirstFrameMs); screen = $S.Screen; seconds = [Math]::Round($elapsed, 1); cpu_percent_of_one_core = [Math]::Round(100 * $used / $elapsed, 2); cpu_percent_of_machine = [Math]::Round(100 * $used / $elapsed / [Environment]::ProcessorCount, 3); reduced_motion = -not $motion }
            [IO.File]::WriteAllText((Join-Path $P.Setup 'measure-idle.json'), ($result | ConvertTo-Json), (New-Object Text.UTF8Encoding($false)))
            $this.Stop(); $window.Close()
        })
        $measureTimer.Start()
    }
})

if (Test-AlreadySetUp) {
    Show-AllSet
    if (-not $MeasureIdle) { $UI.Primary.IsEnabled = $false; Start-SettingsRead; Start-QuietCheck }
} else {
    Show-Screen 'welcome' -Mode 'dormant' -Primary { Start-Checks }
}
$timer.Start()
try { [void]$window.ShowDialog() } finally { $timer.Stop(); Stop-AllWork; $mutex.ReleaseMutex(); $mutex.Dispose() }
