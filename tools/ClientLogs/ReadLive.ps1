param([uint64]$Since = 0, [ValidateRange(1,1024)][int]$Limit = 256, [switch]$Oldest)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$identity = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value + '|' + $root.ToLowerInvariant()
$sha = [Security.Cryptography.SHA256]::Create()
try { $suffix = ([BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($identity)))).Replace('-', '') } finally { $sha.Dispose() }
$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', "CrucysianLogsFeed-$suffix", [IO.Pipes.PipeDirection]::InOut, [IO.Pipes.PipeOptions]::Asynchronous)
try {
    $pipe.Connect(2000)
    $writer = [IO.StreamWriter]::new($pipe, [Text.UTF8Encoding]::new($false), 4096, $true)
    try { $writer.WriteLine((@{since=$Since;limit=$Limit;oldest=[bool]$Oldest} | ConvertTo-Json -Compress)); $writer.Flush() } finally { $writer.Dispose() }
    $reader = [IO.StreamReader]::new($pipe, [Text.UTF8Encoding]::new($false, $true), $false, 4096, $true)
    try {
        while ($true) {
            $read = $reader.ReadLineAsync()
            if (-not $read.Wait(3000)) { throw 'The live feed did not respond in time.' }
            $line = $read.Result
            if ($null -eq $line) { break }
            Write-Output $line
        }
    } finally { $reader.Dispose() }
} catch { throw "Could not read the live feed. Open Client Logs and try again. $($_.Exception.Message)" }
finally { $pipe.Dispose() }
