param([string]$ClientRoot = (Join-Path $PSScriptRoot '..\..\Client'))
$ErrorActionPreference = 'Stop'
$project = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$client = (Resolve-Path -LiteralPath $ClientRoot).Path
$dll = Join-Path $client 'bin\python27.dll'
$expectedDll = 'eaf0139f535c867bb2c7c894ad28af2cc725e550b6f4cac6cf39081ba7c4eb88'
if ((Get-FileHash -LiteralPath $dll -Algorithm SHA256).Hash.ToLowerInvariant() -ne $expectedDll) { throw 'Target Python compiler hash mismatch' }
$build = Join-Path $project '_local\tools\settings-info-compiler'
[IO.Directory]::CreateDirectory($build) | Out-Null
$compiler = Join-Path $build 'DevToolsCompiler.exe'
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319\csc.exe'
& $csc /nologo /platform:x86 /target:exe "/out:$compiler" (Join-Path $PSScriptRoot 'DevToolsCompiler.cs')
if ($LASTEXITCODE -ne 0) { throw 'Build-only compiler bridge failed' }
$source = Join-Path $project 'crates\server\settings_info'
$inputFile = Join-Path $source 'settings_info.py'
$output = Join-Path $source 'settings_info.marshal'
& $compiler '--settings' $dll $inputFile $output
if ($LASTEXITCODE -ne 0) { throw 'Python 2 settings code compilation failed' }
$report = [ordered]@{
    target_python_dll_sha256 = $expectedDll
    settings_source_sha256 = (Get-FileHash -LiteralPath $inputFile -Algorithm SHA256).Hash.ToLowerInvariant()
    settings_code_sha256 = (Get-FileHash -LiteralPath $output -Algorithm SHA256).Hash.ToLowerInvariant()
    settings_code_bytes = (Get-Item -LiteralPath $output).Length
    marshal_version = 2
    compiler_kind = 'owned-target-Python-2.7.1-x86-build-only'
}
$json = $report | ConvertTo-Json
[IO.File]::WriteAllText((Join-Path $source 'settings_info.provenance.json'), $json + "`n", [Text.UTF8Encoding]::new($false))
$report | ConvertTo-Json
