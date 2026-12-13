$ErrorActionPreference = 'Stop'
# Prepares the pinned build tools inside the project (_local\toolchain). Nothing is
# installed system-wide and PATH is never changed outside this process.
# With CRUCYSIAN_PROGRESS=1 it reports measured progress for Setup as
#   CRUCYSIAN_PROGRESS {"step":1|2,"fraction":0..1,"label":"..."}
# step 1 = bytes downloaded of everything still needed, step 2 = installed parts.
$root = Split-Path -Parent $PSScriptRoot
$toolRoot = Join-Path $root '_local\toolchain'
$localCargo = Join-Path $toolRoot 'cargo'
$localRustup = Join-Path $toolRoot 'rustup'
$localGcc = Join-Path $toolRoot 'gcc\mingw64\bin\gcc.exe'
$gccReady = Join-Path $toolRoot 'gcc\.ready'
$rustVersion = '1.100.1-x86_64-pc-windows-gnu'
# rustup-init's minimal profile for this host installs these components.
$rustComponents = 4
$rustup = @{
    Url = 'https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-pc-windows-gnu/rustup-init.exe'
    Size = 14862151
    Sha256 = 'f6289656ce42e1099f3cbc6f10ef6321dfde54773faf599dd36fd3b1f07d9103'
    File = Join-Path $toolRoot 'rustup-init.exe'
}
$compiler = @{
    Url = 'https://github.com/brechtsanders/winlibs_mingw/releases/download/15.2.0posix-13.0.0-ucrt-r1/winlibs-x86_64-posix-seh-gcc-15.2.0-mingw-w64ucrt-13.0.0-r1.zip'
    Size = 263160137
    Sha256 = 'a90aa2449c5214dda0bcb8b6e1ab7d1d83af389c200ca5838639bab4e14c3f08'
    File = Join-Path $toolRoot 'compiler.zip'
}
$reporting = $env:CRUCYSIAN_PROGRESS -eq '1'

function Write-Step([int]$Step, [double]$Fraction, [string]$Label) {
    if ($reporting) { [Console]::Out.WriteLine('CRUCYSIAN_PROGRESS ' + (@{ step = $Step; fraction = [Math]::Round($Fraction, 6); label = $Label } | ConvertTo-Json -Compress)) }
}
# Waits for one or more helper tasks, reporting their combined measured fraction.
function Wait-Work([object[]]$Work, [int]$Step, [string]$Label, [scriptblock]$Fraction) {
    while ($true) {
        Write-Step $Step (& $Fraction) $Label
        if (@($Work | Where-Object { -not $_.Done }).Count -eq 0) { break }
        Start-Sleep -Milliseconds 150
    }
    foreach ($w in $Work) { if ($w.Error) { throw $w.Error } }
}

try {
    $rustReady = $false
    if (Test-Path -LiteralPath (Join-Path $localCargo 'bin\cargo.exe')) {
        $env:CARGO_HOME = $localCargo; $env:RUSTUP_HOME = $localRustup
        $env:Path = (Join-Path $localCargo 'bin') + ';' + $env:Path
        $rustReady = (& (Join-Path $localCargo 'bin\rustup.exe') toolchain list | Out-String) -match [regex]::Escape($rustVersion)
    } elseif (Get-Command rustup.exe -ErrorAction SilentlyContinue) {
        $rustReady = (& rustup.exe toolchain list | Out-String) -match [regex]::Escape($rustVersion)
    }
    $gccOk = ((Test-Path -LiteralPath $localGcc) -and (Test-Path -LiteralPath $gccReady)) -or [bool](Get-Command gcc.exe -ErrorAction SilentlyContinue)
    if ($rustReady -and $gccOk) {
        Write-Step 1 1 'Build tools are ready'
        Write-Step 2 1 'Build tools are ready'
        Write-Host 'Build tools are ready.'
        exit 0
    }

    Write-Host 'Preparing the project-local build tools. This may take a few minutes...'
    . (Join-Path $PSScriptRoot 'setup\Native.ps1')
    Use-ModernTls
    Import-SetupNative -Cache (Join-Path $root '_local\setup\cache')
    New-Item -ItemType Directory -Force -Path $toolRoot | Out-Null
    $needed = @()
    if (-not $rustReady) { $needed += $rustup }
    if (-not $gccOk) { $needed += $compiler }

    # Step 1: the publisher's checksum must agree with the pinned one, then the
    # downloads run together; progress is bytes received of the bytes needed.
    foreach ($item in $needed) {
        $client = New-Object Net.WebClient
        $client.Headers['User-Agent'] = 'CrucysianSetup'
        try { $published = $client.DownloadString($item.Url + '.sha256') } finally { $client.Dispose() }
        if ($published -notmatch '(?i)\b[0-9a-f]{64}\b' -or $Matches[0].ToLowerInvariant() -ne $item.Sha256) { throw 'The publisher checksum differs from the pinned version.' }
    }
    $downloads = @($needed | ForEach-Object { New-Object Crucysian.Setup.DownloadWork($_.Url, $_.File, [long]$_.Size, $_.Sha256) })
    $totalBytes = 0.0; foreach ($item in $needed) { $totalBytes += $item.Size }   # Measure-Object cannot read hashtable keys in PowerShell 5.1
    foreach ($d in $downloads) { $d.Start() }
    Wait-Work $downloads 1 'Getting the tools' {
        $received = 0.0
        for ($i = 0; $i -lt $downloads.Count; $i++) { $received += $downloads[$i].Fraction * $needed[$i].Size }
        $received / $totalBytes
    }
    $tidied = [long]0

    # Step 2: install Rust (counted by rustup's own components) and unpack the
    # compiler (counted by zip entries), side by side.
    $installs = @()
    if (-not $rustReady) {
        $env:CARGO_HOME = $localCargo; $env:RUSTUP_HOME = $localRustup
        $installs += New-Object Crucysian.Setup.ProcessWork($rustup.File, "-y --no-modify-path --default-host x86_64-pc-windows-gnu --default-toolchain $rustVersion --profile minimal", $toolRoot, $null, [Crucysian.Setup.ProgressFormat]::Rustup, $rustComponents, $null)
    }
    if (-not $gccOk) {
        $gccFolder = Join-Path $toolRoot 'gcc'
        if (Test-Path -LiteralPath $gccFolder) { Remove-Item -LiteralPath $gccFolder -Recurse -Force }
        $installs += New-Object Crucysian.Setup.ZipWork($compiler.File, $gccFolder)
    }
    foreach ($w in $installs) { $w.Start() }
    Wait-Work $installs 2 'Setting up the tools' { ($installs | ForEach-Object { [double]$_.Fraction } | Measure-Object -Average).Average }
    if (-not $rustReady) {
        $tidied += (Get-Item -LiteralPath $rustup.File).Length
        Remove-Item -LiteralPath $rustup.File -Force
    }
    if (-not $gccOk) {
        if (-not (Test-Path -LiteralPath $localGcc)) { throw 'The downloaded compiler is incomplete.' }
        & $localGcc --version | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'The downloaded compiler could not start.' }
        Set-Content -LiteralPath $gccReady -Value 'verified' -Encoding ascii
        $tidied += (Get-Item -LiteralPath $compiler.File).Length
        Remove-Item -LiteralPath $compiler.File -Force
    }
    if ($reporting) { [Console]::Out.WriteLine("CRUCYSIAN_TIDIED $tidied") }
    Write-Host 'Build tools are ready.'
} catch {
    [Console]::Error.WriteLine("Error: Could not prepare the build tools: $($_.Exception.Message)")
    exit 1
}
