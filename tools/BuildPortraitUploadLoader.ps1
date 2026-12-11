param([string]$ClientRoot = (Join-Path $PSScriptRoot '..\..\Client'))
$ErrorActionPreference = 'Stop'
$project = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$client = (Resolve-Path -LiteralPath $ClientRoot).Path
$dll = Join-Path $client 'bin\python27.dll'
$expectedDll = 'eaf0139f535c867bb2c7c894ad28af2cc725e550b6f4cac6cf39081ba7c4eb88'
if ((Get-FileHash -LiteralPath $dll -Algorithm SHA256).Hash.ToLowerInvariant() -ne $expectedDll) { throw 'Target Python compiler hash mismatch' }
$build = Join-Path $project '_local\tools\portrait-proof-compiler'
[IO.Directory]::CreateDirectory($build) | Out-Null
$compiler = Join-Path $build 'DevToolsCompiler.exe'
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319\csc.exe'
& $csc /nologo /platform:x86 /target:exe "/out:$compiler" (Join-Path $PSScriptRoot 'DevToolsCompiler.cs')
if ($LASTEXITCODE -ne 0) { throw 'Build-only compiler bridge failed' }
$source = Join-Path $project 'crates\server\portrait_upload'
$inputFile = Join-Path $source 'login_hook.py'
$output = Join-Path $source 'login_proof.marshal'
& $compiler '--portrait' $dll $inputFile $output
if ($LASTEXITCODE -ne 0) { throw 'Python 2 portrait proof compilation failed' }
$report = [ordered]@{
    target_python_dll_sha256 = $expectedDll
    hook_source_sha256 = (Get-FileHash -LiteralPath $inputFile -Algorithm SHA256).Hash.ToLowerInvariant()
    proof_code_sha256 = (Get-FileHash -LiteralPath $output -Algorithm SHA256).Hash.ToLowerInvariant()
    proof_code_bytes = (Get-Item -LiteralPath $output).Length
    compiler_source_sha256 = (Get-FileHash -LiteralPath (Join-Path $PSScriptRoot 'DevToolsCompiler.cs') -Algorithm SHA256).Hash.ToLowerInvariant()
    marshal_version = 2
    compiler_kind = 'owned-target-Python-2.7.1-x86-build-only'
}
$json = $report | ConvertTo-Json
[IO.File]::WriteAllText((Join-Path $source 'login_proof.provenance.json'), $json + "`n", [Text.UTF8Encoding]::new($false))
$report | ConvertTo-Json
