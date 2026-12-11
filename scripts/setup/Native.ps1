# Loads Setup's native helpers (SetupNative.cs). The first run compiles them into
# the cache folder under a name made from the source hash; later runs load that file.
# Shared by Setup.ps1, ClientSetup.ps1 and bootstrap.ps1, so there is one downloader and one extractor.
function Import-SetupNative {
    param([Parameter(Mandatory)][string]$Cache)
    if ('Crucysian.Setup.Work' -as [type]) { return }
    Add-Type -AssemblyName PresentationFramework, PresentationCore, WindowsBase, System.IO.Compression, System.IO.Compression.FileSystem, System.Web.Extensions
    $source = Join-Path $PSScriptRoot 'SetupNative.cs'
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $id = ([BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($source)))).Replace('-', '').Substring(0, 16) } finally { $sha.Dispose() }
    $dll = Join-Path $Cache "SetupNative-$id.dll"
    if (-not (Test-Path -LiteralPath $dll)) {
        New-Item -ItemType Directory -Force -Path $Cache | Out-Null
        $references = @('System.dll', 'System.Core.dll', 'System.IO.Compression.dll', 'System.IO.Compression.FileSystem.dll', 'System.Web.Extensions.dll', 'System.Xaml.dll',
            [Windows.Data.IValueConverter].Assembly.Location, [Windows.UIElement].Assembly.Location, [Windows.DependencyObject].Assembly.Location)
        $temp = "$dll.$PID.tmp"
        # Compile to a file without loading it here, so the finished file can be moved into place.
        $parameters = New-Object System.CodeDom.Compiler.CompilerParameters
        $parameters.GenerateInMemory = $false
        $parameters.OutputAssembly = $temp
        $parameters.CompilerOptions = '/optimize+'
        $parameters.ReferencedAssemblies.AddRange([string[]]$references)
        $provider = New-Object Microsoft.CSharp.CSharpCodeProvider
        try { $compiled = $provider.CompileAssemblyFromFile($parameters, $source) } finally { $provider.Dispose() }
        if ($compiled.Errors.HasErrors) { throw ('Setup helpers did not compile: ' + (($compiled.Errors | Where-Object { -not $_.IsWarning } | Select-Object -First 3 | ForEach-Object { "line $($_.Line): $($_.ErrorText)" }) -join '; ')) }
        try { Move-Item -LiteralPath $temp -Destination $dll -ErrorAction Stop } catch { if (-not (Test-Path -LiteralPath $dll)) { throw } ; Remove-Item -LiteralPath $temp -Force -ErrorAction SilentlyContinue }
        # Older helper builds are replaced, never accumulated (a copy in use stays until next time).
        Get-ChildItem -LiteralPath $Cache -Filter 'SetupNative-*.dll' -ErrorAction SilentlyContinue | Where-Object { $_.Name -ne [IO.Path]::GetFileName($dll) } | Remove-Item -Force -ErrorAction SilentlyContinue
    }
    Add-Type -LiteralPath $dll
}

# Every request this process makes uses TLS 1.2 (and 1.3 where .NET knows it).
# Windows PowerShell 5.1 does not choose that by itself on some Windows 10 builds.
function Use-ModernTls {
    $protocols = [Net.SecurityProtocolType]::Tls12
    if ([Enum]::GetNames([Net.SecurityProtocolType]) -contains 'Tls13') { $protocols = $protocols -bor [Net.SecurityProtocolType]'Tls13' }
    [Net.ServicePointManager]::SecurityProtocol = $protocols
}
