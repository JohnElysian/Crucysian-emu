param([ValidateRange(1,16)][int]$Workers = 8, [switch]$VerifyOnly)
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath (Join-Path $PSScriptRoot '..\..')
# Get NPC Portraits.bat and Tools.bat name the universe builder (scripts\program.bat).
if (-not $env:CRUCYSIAN_BUILDER) { throw 'Run Get NPC Portraits.bat instead.' }
$manifestText = & $env:CRUCYSIAN_BUILDER npc-portrait-ids
if ($LASTEXITCODE -ne 0) { throw 'Could not read the Crucible NPC identities. Run Setup first.' }
$manifest = ($manifestText -join "`n") | ConvertFrom-Json
# The mirror belongs to this installation. This is the same setting the server uses.
$root = $manifest.directory
if (-not $root) { throw 'Set client.npc_portraits in config/default.toml first.' }
$null = New-Item -ItemType Directory -Force -Path $root
$root = (Resolve-Path -LiteralPath $root).Path
Add-Type -AssemblyName System.Net.Http
Add-Type -ReferencedAssemblies System,System.Net.Http,System.Core -TypeDefinition @'
using System;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Security.Cryptography;
using System.Collections.Concurrent;
using System.Threading;
using System.Threading.Tasks;

public sealed class NpcPortraitResult {
    public int id; public string status; public string sha256; public string error; public int bytes;
}
public sealed class NpcPortraitFetch : IDisposable {
    const int MaxBytes = 2097152;
    readonly HttpClient client;
    public readonly ConcurrentBag<NpcPortraitResult> Results = new ConcurrentBag<NpcPortraitResult>();
    int done;
    public int Done { get { return Volatile.Read(ref done); } }
    public NpcPortraitFetch() {
        ServicePointManager.SecurityProtocol = SecurityProtocolType.Tls12;
        ServicePointManager.DefaultConnectionLimit = 16;
        client = new HttpClient(new HttpClientHandler { AllowAutoRedirect = false, UseProxy = false });
        client.Timeout = TimeSpan.FromSeconds(30);
        client.MaxResponseContentBufferSize = MaxBytes;
        client.DefaultRequestHeaders.UserAgent.ParseAdd("Crucysian-NpcPortraits/1.0");
    }
    static void Validate(byte[] b) {
        if (b.Length < 8 || b.Length > MaxBytes || b[0] != 255 || b[1] != 216 || b[b.Length-2] != 255 || b[b.Length-1] != 217)
            throw new InvalidDataException("Invalid portrait JPEG envelope");
        // Check dimensions before accepting any locally supplied or downloaded JPEG.
        int p = 2;
        while (p + 4 <= b.Length) {
            if (b[p++] != 255) throw new InvalidDataException("Invalid JPEG marker");
            while (p < b.Length && b[p] == 255) p++;
            if (p >= b.Length) break;
            int marker = b[p++];
            if (marker == 216 || marker == 1 || (marker >= 208 && marker <= 215)) continue;
            if (marker == 218 || p + 2 > b.Length) break;
            int length = b[p] * 256 + b[p+1];
            if (length < 2 || p + length > b.Length) throw new InvalidDataException("Truncated JPEG segment");
            if (marker == 192 || marker == 193 || marker == 194) {
                if (length < 8 || b[p+3] * 256 + b[p+4] != 512 || b[p+5] * 256 + b[p+6] != 512)
                    throw new InvalidDataException("Portrait is not 512 by 512");
                return;
            }
            p += length;
        }
        throw new InvalidDataException("JPEG has no supported frame header");
    }
    static byte[] ReadBounded(string path) {
        using (var f = File.OpenRead(path)) {
            if (f.Length > MaxBytes) throw new InvalidDataException("Portrait exceeds size limit");
            var b = new byte[(int)f.Length]; int p = 0;
            while (p < b.Length) { int n = f.Read(b, p, b.Length-p); if (n == 0) throw new EndOfStreamException(); p += n; }
            return b;
        }
    }
    async Task Fetch(int id, string root, bool verifyOnly) {
        var r = new NpcPortraitResult { id = id };
        string file = Path.Combine(root, id + "_512.jpg");
        try {
            byte[] bytes = null;
            if (File.Exists(file)) {
                bytes = ReadBounded(file); Validate(bytes); r.status = "existing";
            } else if (verifyOnly) { r.status = "missing"; }
            else {
                for (int attempt = 0; attempt < 3; attempt++) {
                    using (var response = await client.GetAsync("https://images.evetech.net/characters/" + id + "/portrait?size=512").ConfigureAwait(false)) {
                        if (response.StatusCode == HttpStatusCode.NotFound) { r.status = "missing"; break; }
                        if ((int)response.StatusCode == 429 || (int)response.StatusCode >= 500) {
                            if (attempt == 2) response.EnsureSuccessStatusCode();
                            var retry = response.Headers.RetryAfter;
                            double seconds = retry != null && retry.Delta.HasValue ? retry.Delta.Value.TotalSeconds : 1 << attempt;
                            await Task.Delay(TimeSpan.FromSeconds(Math.Min(30, Math.Max(1, seconds)))).ConfigureAwait(false);
                            continue;
                        }
                        response.EnsureSuccessStatusCode();
                        if (response.Content.Headers.ContentType == null || response.Content.Headers.ContentType.MediaType != "image/jpeg")
                            throw new InvalidDataException("Image service returned a non-JPEG response");
                        bytes = await response.Content.ReadAsByteArrayAsync().ConfigureAwait(false);
                        Validate(bytes);
                        string temp = Path.Combine(root, id + "_" + Guid.NewGuid().ToString("N") + ".tmp");
                        try { File.WriteAllBytes(temp, bytes); File.Move(temp, file); }
                        finally { if (File.Exists(temp)) File.Delete(temp); }
                        r.status = "downloaded"; break;
                    }
                }
            }
            if (bytes != null) {
                r.bytes = bytes.Length;
                using (var sha = SHA256.Create()) r.sha256 = BitConverter.ToString(sha.ComputeHash(bytes)).Replace("-", "").ToLowerInvariant();
            }
        } catch (Exception e) { r.status = "error"; r.error = e.Message; }
        Results.Add(r); Interlocked.Increment(ref done);
    }
    public Task Run(int[] ids, string root, int workers, bool verifyOnly) {
        var queue = new ConcurrentQueue<int>(ids);
        return Task.WhenAll(Enumerable.Range(0, workers).Select(async unused => {
            int id; while (queue.TryDequeue(out id)) await Fetch(id, root, verifyOnly).ConfigureAwait(false);
        }));
    }
    public static void SaveReceipt(string source, string destination) {
        if (File.Exists(destination)) File.Replace(source, destination, null);
        else File.Move(source, destination);
    }
    public void Dispose() { client.Dispose(); }
}
'@
$fetch = New-Object NpcPortraitFetch
try {
    $job = $fetch.Run([int[]]$manifest.ids, $root, $Workers, $VerifyOnly.IsPresent)
    while (-not $job.IsCompleted) {
        $done = $fetch.Done
        Write-Progress -Activity 'Preparing NPC portraits' -Status "$done of $($manifest.ids.Count)" -PercentComplete (100 * $done / $manifest.ids.Count)
        Start-Sleep -Milliseconds 200
    }
    $null = $job.GetAwaiter().GetResult()
    Write-Progress -Activity 'Preparing NPC portraits' -Completed
    $results = @($fetch.Results | Sort-Object id)
    $receipt = [ordered]@{version=1; generated_at=[DateTime]::UtcNow.ToString('o'); build=$manifest.build;
        bulk_sha256=$manifest.bulk_sha256; provider='CCP official image service, modern cosmetic seed';
        base_url='https://images.evetech.net/characters/{id}/portrait?size=512'; portraits=$results}
    $receiptPath = Join-Path $root 'download-receipt.json'
    $temporary = Join-Path $root ('receipt-' + [Guid]::NewGuid().ToString('N') + '.tmp')
    try {
        [IO.File]::WriteAllText($temporary, ($receipt | ConvertTo-Json -Depth 6), (New-Object Text.UTF8Encoding($false)))
        [NpcPortraitFetch]::SaveReceipt($temporary, $receiptPath)
    } finally { if (Test-Path -LiteralPath $temporary) { Remove-Item -LiteralPath $temporary } }
    $missing = @($results | Where-Object status -eq 'missing').Count
    $failed = @($results | Where-Object status -eq 'error').Count
    Write-Host ("{0} portraits ready; {1} unavailable; {2} failed. Receipt: {3}" -f ($results.Count-$missing-$failed), $missing, $failed, $receiptPath)
    if ($failed) { throw 'Some files could not be prepared. Existing valid portraits were preserved. Run again to retry.' }
} finally { $fetch.Dispose() }
