# What Setup and the LAN client's setup both do behind the window: the log, work that
# runs beside it in lanes, and the EVE client download. The script that loads this sets
# $root (the folder it works in), $headless, the places in $P and the state in $S, and
# says what a failure shows (Show-Failure).

# ---------------------------------------------------------------- the client download
# The client download (files.evesharp.dev): two separate 7z archives that unpack straight
# into the client folder. Pinned on 5 Dec 2026 from the download, after
# every one of the 978 files in client-360229.json was matched in them (size and CRC);
# 7zr.exe matches the digest 7-Zip's GitHub release publishes. A file that differs is
# refused, and the unpacked client is checked again file by file.
$ClientArchives = @(
    @{ Url = 'https://files.evesharp.dev/cruc/client/eveonline_360229_1of2.7z'; Size = [long]2406856171; Sha256 = '417bf1233c06c1b4ecb4dfc05224c5945dd7bc27ec5a53d8a1942a000dd53eea' }
    @{ Url = 'https://files.evesharp.dev/cruc/client/eveonline_360229_2of2.7z'; Size = [long]2557009136; Sha256 = 'a4c68e91b7f41be7086ce6768746d72ff3c9667f0100be993205f0869fd409af' }
)
$SevenZipTool = @{ Url = 'https://github.com/ip7z/7zip/releases/download/25.01/7zr.exe'; Size = [long]601088; Sha256 = '27cbe3d5804ad09e90bbcaa916da0d5c3b0be9462d0e0fb6cb54be5ed9030875' }
# Free space asked for, rounded up from measured sizes: both archives (4.96 GB) and the
# unpacked client (10.64 GB) exist together for a moment.
$ClientDownloadFreeBytes = 20GB
# The client download's speed is measured over this many recent seconds.
$DownloadSpeedSeconds = 3

# The state every lane and download uses, for $S.
function New-WorkState {
    @{
        Step = @{}
        Lanes = New-Object System.Collections.ArrayList
        Screen = ''; Mode = ''; Dial = 0.0
        Primary = $null; Secondary = $null
        ClientPath = $null
        Downloading = $false
        Tidied = [long]0
        Started = [Diagnostics.Stopwatch]::StartNew()
        Finished = $false
        ExitCode = 0
    }
}
function Write-SetupLog([string]$Text) {
    $line = '{0,8:N1}s {1}' -f $S.Started.Elapsed.TotalSeconds, $Text
    try { [IO.File]::AppendAllText($P.Log, $line + [Environment]::NewLine, [Text.Encoding]::UTF8) } catch { }
    if ($headless) { [Console]::Out.WriteLine($line) }
}

# ---------------------------------------------------------------- this PC
$MinimumWindowsBuild = 17763    # Windows 10 1809
$FirstArmBuild = 22000          # x64 programs run on ARM from Windows 11
function Test-Windows {
    $build = [Environment]::OSVersion.Version.Build
    $machine = [Crucysian.Setup.Native]::NativeMachine()
    -not ($build -lt $MinimumWindowsBuild -or $machine -eq 'x86' -or ($machine -eq 'arm64' -and $build -lt $FirstArmBuild))
}
# Smart App Control lets no program run that it does not know, such as ours.
function Test-SmartAppControl {
    try { (Get-ItemPropertyValue -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\CI\Policy' -Name 'VerifiedAndReputablePolicyState' -ErrorAction Stop) -eq 1 } catch { $false }
}
function Test-Cloud([string]$Path) {
    foreach ($cloud in @($env:OneDrive, $env:OneDriveConsumer, $env:OneDriveCommercial)) {
        if ($cloud -and ($Path.TrimEnd('\') + '\').StartsWith($cloud.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) { return $true }
    }
    $false
}

# ---------------------------------------------------------------- the client
# A quick look at a folder; the programs that prepare a client check it properly.
function Test-ClientFolder([string]$Path) {
    if (-not $Path) { return 'missing' }
    try {
        if (-not (Test-Path -LiteralPath (Join-Path $Path 'eve.exe')) -or -not (Test-Path -LiteralPath (Join-Path $Path 'bin\blue.dll'))) { return 'missing' }
        $ini = Join-Path $Path 'common.ini'
        if (-not (Test-Path -LiteralPath $ini)) { return 'wrong' }
        if ([IO.File]::ReadAllText($ini) -notmatch '(?im)^\s*build\s*=\s*360229\s*$') { return 'wrong' }
        'ok'
    } catch { 'missing' }
}
function Test-EveRunning([string]$Client) {
    if (-not $Client) { return $false }
    $bin = Join-Path $Client 'bin'
    foreach ($p in @(Get-Process -Name ExeFile -ErrorAction SilentlyContinue)) {
        try { if ($p.Path -and $p.Path.StartsWith($bin, [StringComparison]::OrdinalIgnoreCase)) { return $true } } catch { return $true }
    }
    $false
}

# ---------------------------------------------------------------- tasks and lanes
function New-Env([hashtable]$Values) {
    $d = New-Object 'System.Collections.Generic.Dictionary[string,string]'
    foreach ($k in $Values.Keys) { $d[$k] = $Values[$k] }
    $d
}
function New-ProcessWork([string]$File, [string]$Arguments, [Crucysian.Setup.ProgressFormat]$Format, [int]$KnownTotal = 0, [hashtable]$Environment = @{}) {
    New-Object Crucysian.Setup.ProcessWork($File, $Arguments, $root, (New-Env $Environment), $Format, $KnownTotal, $P.Log)
}
function Quote([string]$Path) { if ($Path.EndsWith('\')) { $Path += '\' }; '"' + $Path + '"' }
function New-Task {
    # Blocks run later from Update-Lanes, so they read their values from -Data (passed as
    # their last argument), never from the variables of the function that made the task.
    # A task fills its step from -From to -To (by default its equal -Part of -Parts), by
    # its work's measured Fraction or by -Fraction, a block that measures it instead.
    # A task with a -Catch takes its own failure and the lane goes on; otherwise it ends it.
    param([int]$Step, [int]$Part = 0, [int]$Parts = 1, [double]$From = -1, [double]$To = -1, [scriptblock]$Start, [scriptblock]$Finish = {}, [scriptblock]$Progress = $null, [scriptblock]$Fraction = $null, [scriptblock]$Catch = $null, [string]$Name, [hashtable]$Data = @{})
    if ($From -lt 0) { $From = $Part / $Parts; $To = ($Part + 1) / $Parts }
    @{ Step = $Step; From = $From; To = $To; Start = $Start; Finish = $Finish; Progress = $Progress; Fraction = $Fraction; Catch = $Catch; Name = $Name; Data = $Data }
}
function Start-Lane([string]$Name, [object[]]$Tasks, [scriptblock]$OnDone) {
    $lane = @{ Name = $Name; Tasks = $Tasks; Index = 0; Work = $null; Done = $false; OnDone = $OnDone }
    [void]$S.Lanes.Add($lane)
    Write-SetupLog "lane $Name started"
    $lane
}
function Set-Step([int]$Step, [double]$Fraction) {
    if ($Step -lt 1 -or $Step -gt $Steps) { return }
    $S.Step[$Step] = [Math]::Max($S.Step[$Step], [Math]::Min(1.0, $Fraction))
}

function Update-Lanes {
    foreach ($lane in @($S.Lanes)) {
        if ($lane.Done) { continue }
        $guard = 0
        while (-not $lane.Done -and $guard++ -lt 32) {
            $task = if ($lane.Index -lt $lane.Tasks.Count) { $lane.Tasks[$lane.Index] } else { $null }
            if ($null -eq $task) {
                $lane.Done = $true
                [void]$S.Lanes.Remove($lane)
                Write-SetupLog "lane $($lane.Name) done"
                & $lane.OnDone
                break
            }
            if ($null -eq $lane.Work) {
                Write-SetupLog "task $($task.Name)"
                $work = & $task.Start $task.Data
                if ($null -eq $work) { & $task.Finish $null $task.Data; Set-Step $task.Step $task.To; $lane.Index++; continue }
                $lane.Work = $work
                $work.Start()
            }
            $w = $lane.Work
            if ($task.Progress) { & $task.Progress $w $task.Data }
            else {
                $fraction = if ($task.Fraction) { & $task.Fraction $w $task.Data } else { $w.Fraction }
                Set-Step $task.Step ($task.From + ($task.To - $task.From) * $fraction)
            }
            if (-not $w.Done) { break }
            if ($w.Error) {
                Write-SetupLog ("task {0} failed: {1}{2}" -f $task.Name, $w.Error, $(if ($w -is [Crucysian.Setup.ProcessWork]) { " (exit code $($w.ExitCode)); last lines: " + (($w.Tail | Select-Object -Last 8) -join ' | ') } else { '' }))
                if (-not $task.Catch) {
                    $lane.Done = $true
                    [void]$S.Lanes.Remove($lane)
                    Show-Failure $task $w
                    return
                }
                & $task.Catch $w $task.Data
            } else { & $task.Finish $w $task.Data }
            Set-Step $task.Step $task.To
            $lane.Work = $null
            $lane.Index++
        }
    }
}
function Stop-AllWork {
    foreach ($lane in @($S.Lanes)) { if ($lane.Work) { try { $lane.Work.Cancel() } catch { } } }
    $S.Lanes.Clear()
    [Crucysian.Setup.Native]::KeepAwake($false)
}
function Get-ResultJson([Crucysian.Setup.ProcessWork]$Work) {
    $text = $Work.ResultText
    $start = $text.IndexOf('{')
    if ($start -lt 0) { return $null }
    # The builder prints one JSON object per line (the result is the last); the server prints one document.
    $lines = @($text.Substring($start) -split "`r?`n" | Where-Object { $_.Trim() })
    try { return ($text.Substring($start) | ConvertFrom-Json) } catch { }
    try { return ($lines[-1] | ConvertFrom-Json) } catch { return $null }
}

# ---------------------------------------------------------------- downloading the client
# Why the download cannot start yet, or nothing.
function Get-SpaceProblem {
    $drive = [IO.Path]::GetPathRoot($P.Client).TrimEnd('\')
    $free = [Crucysian.Setup.Native]::FreeBytes($P.Client)
    $have = [long]0
    foreach ($a in $ClientArchives) { $part = Join-Path $P.Downloads ([IO.Path]::GetFileName($a.Url) + '.part'); if (Test-Path -LiteralPath $part) { $have += (Get-Item -LiteralPath $part).Length } }
    if ($free + $have -lt $ClientDownloadFreeBytes) { "EVE needs {0} GB free on drive {1}. You have {2:N1} GB." -f ($ClientDownloadFreeBytes / 1GB), $drive, ($free / 1GB) }
}
# Downloads, unpacks and checks the client into $P.Client, then runs $OnDone.
function Start-ClientFetch([scriptblock]$OnDone) {
    $S.Downloading = $true
    $S.DownloadSamples = New-Object System.Collections.ArrayList
    $files = @($ClientArchives | ForEach-Object { Join-Path $P.Downloads ([IO.Path]::GetFileName($_.Url)) })
    $total = [double]$SevenZipTool.Size; foreach ($item in $ClientArchives) { $total += $item.Size }
    $tasks = @()
    # All three at once: the server sends each connection at its own pace.
    $tasks += New-Task -Step 0 -Name 'download' -Data @{ Files = $files } -Start {
        param($d)
        $parts = @(New-Object Crucysian.Setup.DownloadWork($SevenZipTool.Url, $P.SevenZip, $SevenZipTool.Size, $SevenZipTool.Sha256))
        for ($i = 0; $i -lt $ClientArchives.Count; $i++) {
            $a = $ClientArchives[$i]
            $parts += New-Object Crucysian.Setup.DownloadWork($a.Url, $d.Files[$i], $a.Size, $a.Sha256)
        }
        New-Object Crucysian.Setup.DownloadGroup(, [Crucysian.Setup.DownloadWork[]]$parts)
    }
    # One measure for the whole download screen: bytes of everything to fetch.
    $S.DownloadBytes = $total
    # Every core but one unpacks; the archives go once the client is out of them.
    $tasks += New-Task -Step 0 -Name 'unpack' -Data @{ Files = $files } -Start {
        param($d)
        Show-Screen 'unpack' -Mode 'charging' -Dial 0
        if (Test-Path -LiteralPath $P.ClientPartial) { Remove-Item -LiteralPath $P.ClientPartial -Recurse -Force }
        New-Object Crucysian.Setup.UnpackWork($P.SevenZip, [string[]]$d.Files, $P.ClientPartial, $P.Log)
    } -Progress { param($w) Set-Dial $w.Fraction } -Finish {
        param($w, $d)
        foreach ($file in $d.Files) {
            $S.Tidied += (Get-Item -LiteralPath $file).Length
            Remove-Item -LiteralPath $file -Force
        }
    }
    $tasks += New-Task -Step 0 -Name 'check client' -Start {
        Show-Screen 'verify' -Mode 'charging' -Dial 0
        New-Object Crucysian.Setup.ManifestWork($P.ClientPartial, $P.Manifest)
    } -Progress { param($w) Set-Dial $w.Fraction } -Finish {
        if (Test-Path -LiteralPath $P.Client) { throw 'A Client folder already exists here.' }
        Rename-Item -LiteralPath $P.ClientPartial -NewName 'Client'
        $S.Tidied += (Get-Item -LiteralPath $P.SevenZip).Length
        Remove-Item -LiteralPath (Split-Path -Parent $P.SevenZip) -Recurse -Force
    }
    Show-Screen 'download' -Mode 'charging' -Dial 0 -Line ('0 GB of {0:N1} GB' -f ($total / 1e9))
    $S.DownloadDone = $OnDone
    [void](Start-Lane 'client' $tasks { $S.Downloading = $false; & $S.DownloadDone })
}
# Download screen numbers: bytes received of all three files (the archives and 7zr),
# and how fast they are arriving.
function Update-DownloadScreen {
    if (-not $S.Downloading -or $S.Screen -ne 'download') { return }
    $received = 0.0
    foreach ($f in @($P.SevenZip) + @($ClientArchives | ForEach-Object { Join-Path $P.Downloads ([IO.Path]::GetFileName($_.Url)) })) {
        if (Test-Path -LiteralPath $f) { $received += (Get-Item -LiteralPath $f).Length }
        elseif (Test-Path -LiteralPath "$f.part") { $received += (Get-Item -LiteralPath "$f.part").Length }
    }
    Set-Dial ($received / $S.DownloadBytes)
    $line = '{0:N1} GB of {1:N1} GB' -f ($received / 1e9), ($S.DownloadBytes / 1e9)
    $speed = Get-DownloadSpeed $received
    if ($speed) { $line = '{0}  {1}  {2}' -f $line, [char]0x00B7, $speed }
    Set-Line $line
}
# The download speed: bytes that arrived over the last $DownloadSpeedSeconds, measured
# on each screen update. Nothing is shown until a full second has been measured.
function Get-DownloadSpeed([double]$Received) {
    $now = $S.Started.Elapsed.TotalSeconds
    $samples = $S.DownloadSamples
    [void]$samples.Add(@($now, $Received))
    while ($samples.Count -gt 2 -and $now - $samples[1][0] -ge $DownloadSpeedSeconds) { $samples.RemoveAt(0) }
    $span = $now - $samples[0][0]
    if ($span -lt 1) { return $null }
    $rate = [Math]::Max(0, ($Received - $samples[0][1]) / $span)
    if ($rate -ge 1e6) { '{0:N1} MB/s' -f ($rate / 1e6) } else { '{0:N0} KB/s' -f ($rate / 1e3) }
}
# An explicit Stop removes the unfinished download (a crash keeps it to resume).
function Remove-ClientDownload {
    Start-Sleep -Milliseconds 300
    foreach ($f in Get-ChildItem -LiteralPath $P.Downloads -Filter '*.part' -ErrorAction SilentlyContinue) { Remove-Item -LiteralPath $f.FullName -Force -ErrorAction SilentlyContinue }
    if (Test-Path -LiteralPath $P.ClientPartial) { Remove-Item -LiteralPath $P.ClientPartial -Recurse -Force -ErrorAction SilentlyContinue }
}
# The screen a failed download shows, or nothing when something else failed.
function Get-DownloadProblem($Work) {
    if ($Work -isnot [Crucysian.Setup.DownloadWork] -and $Work -isnot [Crucysian.Setup.DownloadGroup]) { return }
    $message = [string]$Work.Error
    if ($message -like '*did not pass*' -or $message -like '*unexpected size*' -or $message -like '*larger than*') { 'dlbad' } else { 'dlstopped' }
}
# One plain sentence for the user; the tools already speak plainly, build errors do not.
function Get-PlainSentence([string]$Message) {
    if (-not $Message -or $Message.Length -gt 160 -or $Message -match '^(error\[|error:|warning)') { return "Try again. If it keeps happening, restart your PC and open Setup again." }
    $Message.TrimEnd('.') + '.'
}
