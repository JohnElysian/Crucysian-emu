// Setup's native helpers, compiled once by Windows PowerShell (C# 5) and cached in
// _local\setup\cache. Every long task runs on its own thread and only publishes
// measured counts; the window polls them. Nothing here changes system settings.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.IO.Compression;
using System.Net;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;

namespace Crucysian.Setup
{
    /// One background task with measured progress. Completed/Total are counts of
    /// finished work (bytes, entries, units); nothing is estimated from time. Elapsed
    /// is the task's real running time, shown so a long step visibly keeps going.
    public abstract class Work
    {
        private readonly object gate = new object();
        private readonly Stopwatch clock = new Stopwatch();
        private long completed;
        private long total;
        private string label = "";
        private volatile bool done;
        private volatile string error;
        protected readonly CancellationTokenSource Cancellation = new CancellationTokenSource();

        public bool Done { get { return done; } }
        public string Error { get { return error; } }
        public bool Cancelled { get { return Cancellation.IsCancellationRequested; } }
        public string Label { get { lock (gate) { return label; } } }
        public long Completed { get { lock (gate) { return completed; } } }
        public long Total { get { lock (gate) { return total; } } }

        /// Seconds since the task started (real time, for display only).
        public double Elapsed { get { return clock.Elapsed.TotalSeconds; } }

        /// Measured fraction of this task, 0..1. A task without a known total reports 0
        /// until it finishes.
        public double Fraction
        {
            get
            {
                lock (gate)
                {
                    if (done && error == null) return 1.0;
                    if (total <= 0) return 0.0;
                    return Math.Max(0.0, Math.Min(1.0, (double)completed / total));
                }
            }
        }

        protected void Report(long doneCount, long totalCount, string text)
        {
            lock (gate)
            {
                completed = doneCount;
                total = totalCount;
                if (text != null) label = text;
            }
        }

        /// For work measured on several threads at once: a thread that reports late never
        /// moves the count back.
        protected void ReportRising(long doneCount, long totalCount)
        {
            lock (gate)
            {
                total = totalCount;
                if (doneCount > completed) completed = doneCount;
            }
        }

        protected void Fail(string message) { error = message; }

        public void Start()
        {
            clock.Start();
            var thread = new Thread(Run);
            thread.IsBackground = true;
            thread.Start();
        }

        public void RunSynchronously() { clock.Start(); Run(); }

        private void Run()
        {
            try { Execute(); }
            catch (OperationCanceledException) { if (error == null) error = "Stopped."; }
            catch (Exception e) { if (error == null) error = e.Message; }
            finally { done = true; clock.Stop(); }
        }

        public virtual void Cancel() { Cancellation.Cancel(); }

        protected abstract void Execute();
    }

    /// Resumable HTTPS download. Bytes go to "<destination>.part"; an interrupted
    /// download continues with an HTTP Range request. The finished file must match
    /// the pinned SHA-256 (and size when given) before it is renamed into place.
    /// An empty pinned hash refuses to download at all.
    public sealed class DownloadWork : Work
    {
        private readonly string url;
        private readonly string destination;
        private readonly long expectedSize;
        private readonly string sha256;

        public DownloadWork(string url, string destination, long expectedSize, string sha256)
        {
            this.url = url;
            this.destination = destination;
            this.expectedSize = expectedSize;
            this.sha256 = (sha256 ?? "").Trim().ToLowerInvariant();
        }

        public string PartPath { get { return destination + ".part"; } }
        public long ExpectedSize { get { return expectedSize; } }

        protected override void Execute()
        {
            if (!Regex.IsMatch(sha256, "^[0-9a-f]{64}$"))
                throw new InvalidOperationException("This download is not approved yet.");
            if (File.Exists(destination) && Verify(destination)) { long n = new FileInfo(destination).Length; Report(n, n, null); return; }
            Directory.CreateDirectory(Path.GetDirectoryName(destination));
            string part = PartPath;
            int attempts = 0;
            while (true)
            {
                Cancellation.Token.ThrowIfCancellationRequested();
                try { Transfer(part); break; }
                catch (WebException e)
                {
                    // Transient failures resume from the bytes already kept.
                    if (++attempts >= 4 || Cancelled) throw new IOException(Plain(e), e);
                    Thread.Sleep(1000 * attempts);
                }
                catch (IOException)
                {
                    if (++attempts >= 4 || Cancelled) throw;
                    Thread.Sleep(1000 * attempts);
                }
            }
            if (!Verify(part))
            {
                File.Delete(part);
                throw new InvalidDataException("The download did not pass its check.");
            }
            if (File.Exists(destination)) File.Delete(destination);
            File.Move(part, destination);
        }

        private void Transfer(string part)
        {
            long have = File.Exists(part) ? new FileInfo(part).Length : 0;
            if (expectedSize > 0 && have > expectedSize) { File.Delete(part); have = 0; }
            if (expectedSize > 0 && have == expectedSize) { Report(have, expectedSize, null); return; }
            var request = (HttpWebRequest)WebRequest.Create(url);
            request.UserAgent = "CrucysianSetup";
            request.Timeout = 30000;
            request.ReadWriteTimeout = 30000;
            request.AutomaticDecompression = DecompressionMethods.None;
            if (have > 0) request.AddRange(have);
            using (var response = (HttpWebResponse)request.GetResponse())
            {
                bool partial = response.StatusCode == HttpStatusCode.PartialContent;
                if (have > 0 && !partial) have = 0; // The server restarted from the beginning.
                long length = response.ContentLength;
                long total = expectedSize > 0 ? expectedSize : (length >= 0 ? have + length : -1);
                if (expectedSize > 0 && length >= 0 && have + length != expectedSize)
                    throw new InvalidDataException("The download has an unexpected size.");
                using (var input = response.GetResponseStream())
                using (var output = new FileStream(part, have > 0 ? FileMode.Append : FileMode.Create, FileAccess.Write, FileShare.Read, 1 << 20))
                {
                    var buffer = new byte[1 << 20];
                    long written = have;
                    Report(written, total, null);
                    int read;
                    while ((read = input.Read(buffer, 0, buffer.Length)) > 0)
                    {
                        Cancellation.Token.ThrowIfCancellationRequested();
                        output.Write(buffer, 0, read);
                        written += read;
                        if (total > 0 && written > total) throw new InvalidDataException("The download is larger than expected.");
                        Report(written, total, null);
                    }
                    if (total > 0 && written != total) throw new IOException("The download ended early.");
                }
            }
        }

        private bool Verify(string path)
        {
            if (expectedSize > 0 && new FileInfo(path).Length != expectedSize) return false;
            return Hashing.Sha256File(path, null, Cancellation.Token) == sha256;
        }

        private static string Plain(WebException e)
        {
            var http = e.Response as HttpWebResponse;
            if (http != null) return "The download server answered " + (int)http.StatusCode + ".";
            return "The download could not reach its server.";
        }
    }

    /// Several downloads at once: the client archives' server sends each connection at
    /// its own pace, so both archives together arrive faster than one after the other
    /// (5 GB in 149 s together, against 92 s for the first archive alone, 5 Dec 2026).
    /// Progress is bytes received of all their pinned sizes; the first failure stops the rest.
    public sealed class DownloadGroup : Work
    {
        private readonly DownloadWork[] parts;
        public DownloadGroup(DownloadWork[] parts) { this.parts = parts; }

        protected override void Execute()
        {
            long total = 0;
            foreach (var part in parts) total += part.ExpectedSize;
            Report(0, total, null);
            foreach (var part in parts) part.Start();
            while (true)
            {
                long completed = 0;
                bool all = true;
                foreach (var part in parts)
                {
                    completed += part.Completed;
                    if (!part.Done) all = false;
                    else if (part.Error != null)
                    {
                        foreach (var other in parts) other.Cancel();
                        throw new IOException(part.Error);
                    }
                }
                Report(completed, total, null);
                if (all) return;
                if (Cancelled) { foreach (var part in parts) part.Cancel(); throw new OperationCanceledException(); }
                Thread.Sleep(100);
            }
        }

        public override void Cancel()
        {
            base.Cancel();
            foreach (var part in parts) part.Cancel();
        }
    }

    /// Unpacks the client's 7z archives on every core but one. Each archive keeps every
    /// file in its own block, so several 7zr processes can each take a share of the files
    /// without decoding anything twice; one 7zr uses one core (the first archive: 99 s
    /// alone, 8 s split 23 ways on a 12-core PC, 5 Dec 2026). Files go out largest first,
    /// in chunks. A file in more than one archive comes from the last, as unpacking them
    /// in order would leave it. Progress is bytes unpacked, from each 7zr's own percentage
    /// of its chunk.
    public sealed class UnpackWork : Work
    {
        private const long ChunkBytes = 64L << 20;
        /// 7zr's own percentage of its chunk (-bsp1).
        private static readonly Regex Percent = new Regex(@"(\d{1,3})%", RegexOptions.Compiled);
        private readonly string sevenZip;
        private readonly string[] archives;
        private readonly string destination;
        private readonly string logPath;
        private readonly List<Process> running = new List<Process>();
        private volatile string problem;

        private sealed class Chunk
        {
            public string Archive;
            public readonly List<string> Paths = new List<string>();
            public long Bytes;
        }

        public UnpackWork(string sevenZip, string[] archives, string destination, string logPath)
        {
            this.sevenZip = sevenZip;
            this.archives = archives;
            this.destination = destination;
            this.logPath = string.IsNullOrEmpty(logPath) ? null : logPath;
        }

        protected override void Execute()
        {
            var clock = Stopwatch.StartNew();
            // Every file by its path; a later archive's copy replaces an earlier one's.
            var owner = new Dictionary<string, KeyValuePair<int, long>>(StringComparer.OrdinalIgnoreCase);
            for (int a = 0; a < archives.Length; a++)
                foreach (var file in List(archives[a]))
                    owner[file.Key] = new KeyValuePair<int, long>(a, file.Value);
            var files = new List<KeyValuePair<string, KeyValuePair<int, long>>>(owner);
            files.Sort(delegate (KeyValuePair<string, KeyValuePair<int, long>> x, KeyValuePair<string, KeyValuePair<int, long>> y) { return y.Value.Value.CompareTo(x.Value.Value); });
            var open = new Chunk[archives.Length];
            var chunks = new List<Chunk>();
            long total = 0;
            foreach (var file in files)
            {
                int a = file.Value.Key;
                if (open[a] == null) { open[a] = new Chunk { Archive = archives[a] }; chunks.Add(open[a]); }
                open[a].Paths.Add(file.Key);
                open[a].Bytes += file.Value.Value;
                total += file.Value.Value;
                if (open[a].Bytes >= ChunkBytes) open[a] = null;
            }
            int workers = Math.Min(Cores.Spare, Math.Max(1, chunks.Count));
            Log(string.Format(CultureInfo.InvariantCulture, "unpack: {0} files, {1:F2} GB, {2} chunks, {3} at once", files.Count, total / 1e9, chunks.Count, workers));
            Directory.CreateDirectory(destination);
            string lists = destination + ".lists";
            if (Directory.Exists(lists)) Directory.Delete(lists, true);
            Directory.CreateDirectory(lists);
            long finished = 0;
            var current = new long[workers];
            int next = -1;
            Report(0, total, null);
            try
            {
                var threads = new Thread[workers];
                for (int w = 0; w < workers; w++)
                {
                    int slot = w;
                    threads[w] = new Thread(delegate ()
                    {
                        try
                        {
                            while (problem == null && !Cancelled)
                            {
                                int index = Interlocked.Increment(ref next);
                                if (index >= chunks.Count) return;
                                var chunk = chunks[index];
                                string list = Path.Combine(lists, index.ToString(CultureInfo.InvariantCulture) + ".txt");
                                File.WriteAllLines(list, chunk.Paths, new UTF8Encoding(false));
                                Extract(chunk, list, delegate (int percent)
                                {
                                    Interlocked.Exchange(ref current[slot], chunk.Bytes * percent / 100);
                                    ReportAll(ref finished, current, total);
                                });
                                Interlocked.Exchange(ref current[slot], 0);
                                Interlocked.Add(ref finished, chunk.Bytes);
                                ReportAll(ref finished, current, total);
                            }
                        }
                        catch (Exception e) { Stop(e.Message); }
                    });
                    threads[w].IsBackground = true;
                    threads[w].Start();
                }
                foreach (var thread in threads) thread.Join();
            }
            finally
            {
                try { Directory.Delete(lists, true); } catch { }
            }
            if (Cancelled) throw new OperationCanceledException();
            if (problem != null) throw new InvalidDataException(problem);
            Log(string.Format(CultureInfo.InvariantCulture, "unpack: done in {0:F1} s", clock.Elapsed.TotalSeconds));
        }

        private void ReportAll(ref long finished, long[] current, long total)
        {
            long sum = Interlocked.Read(ref finished);
            for (int i = 0; i < current.Length; i++) sum += Interlocked.Read(ref current[i]);
            ReportRising(Math.Min(sum, total), total);
        }

        /// The archive's files and their unpacked sizes (folders left out).
        private List<KeyValuePair<string, long>> List(string archive)
        {
            string text = Run("l -slt -sccUTF-8 " + Quote(archive), null);
            int start = text.IndexOf("\n----------", StringComparison.Ordinal);
            if (start < 0) throw new InvalidDataException("The client archive could not be read.");
            var files = new List<KeyValuePair<string, long>>();
            string path = null, attributes = "";
            long size = -1;
            foreach (string raw in (text.Substring(start + 11) + "\n\n").Split('\n'))
            {
                string line = raw.TrimEnd('\r');
                if (line.Length == 0)
                {
                    if (path != null && !attributes.StartsWith("D", StringComparison.Ordinal))
                    {
                        if (size < 0 || Path.IsPathRooted(path) || Array.IndexOf(path.Split('\\', '/'), "..") >= 0)
                            throw new InvalidDataException("The client archive contains an unsafe path.");
                        files.Add(new KeyValuePair<string, long>(path, size));
                    }
                    path = null; attributes = ""; size = -1;
                    continue;
                }
                if (line.StartsWith("Path = ", StringComparison.Ordinal)) path = line.Substring(7);
                else if (line.StartsWith("Size = ", StringComparison.Ordinal)) long.TryParse(line.Substring(7), NumberStyles.None, CultureInfo.InvariantCulture, out size);
                else if (line.StartsWith("Attributes = ", StringComparison.Ordinal)) attributes = line.Substring(13);
            }
            return files;
        }

        private void Extract(Chunk chunk, string list, Action<int> percent)
        {
            Run("x -y -bso0 -bsp1 -scsUTF-8 -sccUTF-8 -r- " + Quote("-o" + destination) + " " + Quote(chunk.Archive) + " " + Quote("@" + list), percent);
        }

        /// Runs 7zr. With a percentage callback, standard output is 7zr's progress;
        /// otherwise it is returned.
        private string Run(string arguments, Action<int> percent)
        {
            var info = new ProcessStartInfo(sevenZip, arguments);
            info.UseShellExecute = false;
            info.CreateNoWindow = true;
            info.RedirectStandardOutput = true;
            info.RedirectStandardError = true;
            info.StandardOutputEncoding = Encoding.UTF8;
            info.StandardErrorEncoding = Encoding.UTF8;
            var errors = new StringBuilder();
            var output = new StringBuilder();
            var process = new Process { StartInfo = info };
            process.ErrorDataReceived += delegate (object sender, DataReceivedEventArgs e) { if (e.Data != null) lock (errors) errors.AppendLine(e.Data); };
            process.Start();
            lock (running) running.Add(process);
            try
            {
                process.BeginErrorReadLine();
                var reader = process.StandardOutput;
                var buffer = new char[4096];
                var segment = new StringBuilder();
                int count;
                while ((count = reader.Read(buffer, 0, buffer.Length)) > 0)
                {
                    if (percent == null) { output.Append(buffer, 0, count); continue; }
                    for (int i = 0; i < count; i++)
                    {
                        char c = buffer[i];
                        if (c != '\b' && c != '\r' && c != '\n') { if (segment.Length < 4096) segment.Append(c); continue; }
                        var m = Percent.Match(segment.ToString());
                        if (m.Success) percent(Math.Min(100, int.Parse(m.Groups[1].Value, CultureInfo.InvariantCulture)));
                        segment.Clear();
                    }
                }
                process.WaitForExit();
                if (process.ExitCode != 0 && !Cancelled)
                {
                    string said;
                    lock (errors) said = errors.ToString().Trim();
                    Log("7zr " + arguments + " stopped with code " + process.ExitCode + ": " + said.Replace(Environment.NewLine, " | "));
                    throw new InvalidDataException("The client could not be unpacked.");
                }
                return output.ToString();
            }
            finally
            {
                lock (running) running.Remove(process);
                process.Dispose();
            }
        }

        private void Stop(string message)
        {
            if (problem == null) problem = message;
            KillAll();
        }

        public override void Cancel()
        {
            base.Cancel();
            KillAll();
        }

        private void KillAll()
        {
            lock (running)
                foreach (var process in running)
                    try { if (!process.HasExited) process.Kill(); } catch { }
        }

        private static string Quote(string text) { return "\"" + text + "\""; }

        private void Log(string line)
        {
            if (logPath == null) return;
            try { lock (running) File.AppendAllText(logPath, line + Environment.NewLine, Encoding.UTF8); } catch (IOException) { }
        }
    }

    /// Checks that each address answers over HTTPS (any HTTP status counts as reachable).
    /// Progress is addresses answered. Error names nothing technical: the caller shows one sentence.
    public sealed class ReachWork : Work
    {
        private readonly string[] urls;
        public ReachWork(string[] urls) { this.urls = urls; }

        protected override void Execute()
        {
            int answered = 0, failed = 0;
            Report(0, urls.Length, null);
            var threads = new List<Thread>();
            foreach (string url in urls)
            {
                string target = url;
                var thread = new Thread(delegate ()
                {
                    bool ok = false;
                    try
                    {
                        var request = (HttpWebRequest)WebRequest.Create(target);
                        request.Method = "HEAD";
                        request.UserAgent = "CrucysianSetup";
                        request.Timeout = 8000;
                        using (request.GetResponse()) { }
                        ok = true;
                    }
                    catch (WebException e) { ok = e.Response != null; }
                    catch (Exception) { }
                    lock (urls) { if (ok) answered++; else failed++; Report(answered + failed, urls.Length, null); }
                });
                thread.IsBackground = true;
                threads.Add(thread);
                thread.Start();
            }
            foreach (var t in threads) t.Join();
            if (failed > 0) Fail("offline");
        }
    }

    /// Extracts a zip with one progress step per entry. Every entry must stay inside
    /// the destination folder.
    public sealed class ZipWork : Work
    {
        private readonly string zip;
        private readonly string destination;
        public ZipWork(string zip, string destination) { this.zip = zip; this.destination = destination; }

        protected override void Execute()
        {
            string root = Path.GetFullPath(destination).TrimEnd('\\') + "\\";
            using (var archive = ZipFile.OpenRead(zip))
            {
                int total = archive.Entries.Count, index = 0;
                Report(0, total, null);
                foreach (var entry in archive.Entries)
                {
                    Cancellation.Token.ThrowIfCancellationRequested();
                    string target = Path.GetFullPath(Path.Combine(root, entry.FullName));
                    if (!target.StartsWith(root, StringComparison.OrdinalIgnoreCase))
                        throw new InvalidDataException("The archive contains an unsafe path.");
                    if (entry.FullName.EndsWith("/") || entry.FullName.EndsWith("\\")) Directory.CreateDirectory(target);
                    else
                    {
                        Directory.CreateDirectory(Path.GetDirectoryName(target));
                        entry.ExtractToFile(target, true);
                    }
                    Report(++index, total, null);
                }
            }
        }
    }

    /// Checks a folder against a manifest of relative paths, sizes and SHA-256 values, on
    /// every core but one, largest files first. Progress is bytes hashed.
    public sealed class ManifestWork : Work
    {
        private readonly string root;
        private readonly string manifest;
        public ManifestWork(string root, string manifest) { this.root = root; this.manifest = manifest; }

        protected override void Execute()
        {
            var entries = Manifest.Load(manifest);
            entries.Sort(delegate (ManifestEntry x, ManifestEntry y) { return y.Size.CompareTo(x.Size); });
            long total = 0;
            foreach (var e in entries) total += e.Size;
            long done = 0;
            Report(0, total, null);
            var options = new ParallelOptions { MaxDegreeOfParallelism = Cores.Spare, CancellationToken = Cancellation.Token };
            try
            {
                Parallel.ForEach(entries, options, delegate (ManifestEntry e)
                {
                    string path = Path.Combine(root, e.Path.Replace('/', '\\'));
                    var info = new FileInfo(path);
                    if (!info.Exists) throw new InvalidDataException("A client file is missing: " + e.Path);
                    if (info.Length != e.Size) throw new InvalidDataException("A client file has the wrong size: " + e.Path);
                    long counted = 0;
                    string hash = Hashing.Sha256File(path, delegate (long n)
                    {
                        ReportRising(Interlocked.Add(ref done, n - counted), total);
                        counted = n;
                    }, Cancellation.Token);
                    if (hash != e.Sha256) throw new InvalidDataException("A client file did not pass its check: " + e.Path);
                });
            }
            catch (AggregateException failed)
            {
                // The first file that failed names the problem.
                throw failed.Flatten().InnerExceptions[0];
            }
        }
    }

    /// How many things Setup runs at once for heavy work: every core but one, so the PC
    /// stays responsive.
    public static class Cores
    {
        public static int Spare { get { return Math.Max(1, Environment.ProcessorCount - 1); } }
    }

    public sealed class ManifestEntry
    {
        public string Path;
        public long Size;
        public string Sha256;
    }

    public static class Manifest
    {
        /// Format: {"build":360229,"files":[["relative/path",size,"sha256"],...]}.
        public static List<ManifestEntry> Load(string path)
        {
            var serializer = new JavaScriptSerializer();
            serializer.MaxJsonLength = 16 * 1024 * 1024;
            var root = serializer.Deserialize<Dictionary<string, object>>(File.ReadAllText(path, Encoding.UTF8));
            var list = new List<ManifestEntry>();
            foreach (var item in (System.Collections.ArrayList)root["files"])
            {
                var row = (System.Collections.ArrayList)item;
                list.Add(new ManifestEntry { Path = (string)row[0], Size = Convert.ToInt64(row[1], CultureInfo.InvariantCulture), Sha256 = ((string)row[2]).ToLowerInvariant() });
            }
            return list;
        }

        public static long TotalBytes(string path)
        {
            long total = 0;
            foreach (var e in Load(path)) total += e.Size;
            return total;
        }
    }

    public static class Hashing
    {
        /// Windows' own SHA-256 (CNG), never slower than .NET's managed one.
        public static string Sha256File(string path, Action<long> progress, CancellationToken token)
        {
            using (var sha = new SHA256Cng())
            using (var stream = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete, 1 << 20))
            {
                var buffer = new byte[1 << 20];
                long done = 0;
                int read;
                while ((read = stream.Read(buffer, 0, buffer.Length)) > 0)
                {
                    token.ThrowIfCancellationRequested();
                    sha.TransformBlock(buffer, 0, read, null, 0);
                    done += read;
                    if (progress != null) progress(done);
                }
                sha.TransformFinalBlock(buffer, 0, 0);
                return BitConverter.ToString(sha.Hash).Replace("-", "").ToLowerInvariant();
            }
        }
    }

    /// How a child process reports measured progress.
    public enum ProgressFormat
    {
        None,
        /// Lines of JSON with "completed" and "total" (the universe builder, the server
        /// check, and bootstrap's "CRUCYSIAN_PROGRESS {json}" lines with "fraction").
        Events,
        /// Cargo's own unit counter ("Building [...] 120/310: crate, crate"). The names
        /// after the colon, the units compiling now, become the label. Before it
        /// compiles, a first build looks its packages up on crates.io ("Fetch 84
        /// complete; 12 pending") and downloads them ("Downloading 40 crates" left,
        /// one "Downloaded name vX" per crate): see Fetched and Downloaded.
        Cargo,
        /// rustup-init: "installing component" lines out of a known component count.
        Rustup,
        /// The server's "startup: ..." lines, one per finished stage, out of a known count.
        Startup,
    }

    /// Runs a child process with redirected output. Both pipes are read on their own
    /// threads, split on CR and LF, and parsed for progress. Only a bounded tail is kept.
    public sealed class ProcessWork : Work
    {
        private static readonly Regex CargoUnits = new Regex(@"Building \[[^\]]*\]\s+(\d+)/(\d+)(?::\s*(.*))?", RegexOptions.Compiled);
        private static readonly Regex CargoFetch = new Regex(@"^\s*Fetch (\d+) complete", RegexOptions.Compiled);
        private static readonly Regex CargoDownloading = new Regex(@"^\s*Downloading (\d+) crates?\b", RegexOptions.Compiled);
        private static readonly Regex CargoDownloaded = new Regex(@"^\s*Downloaded \S+ v\d", RegexOptions.Compiled);
        private static readonly Regex Number = new Regex("\"(completed|total)\"\\s*:\\s*(\\d+)", RegexOptions.Compiled);
        private static readonly Regex FractionField = new Regex("\"fraction\"\\s*:\\s*([0-9.eE+-]+)", RegexOptions.Compiled);
        private static readonly Regex LabelField = new Regex("\"label\"\\s*:\\s*\"((?:[^\"\\\\]|\\\\.)*)\"", RegexOptions.Compiled);
        private static readonly Regex StepField = new Regex("\"step\"\\s*:\\s*(\\d+)", RegexOptions.Compiled);

        private readonly ProcessStartInfo info;
        private readonly ProgressFormat format;
        private readonly int knownTotal;
        private readonly object lines = new object();
        private readonly LinkedList<string> tail = new LinkedList<string>();
        private readonly StringBuilder result = new StringBuilder();
        private readonly string logPath;
        private Process process;
        private long units;
        private int step;
        private long fetched;
        private long downloaded;
        private long downloadsLeft = -1;

        public ProcessWork(string file, string arguments, string workingDirectory, Dictionary<string, string> environment, ProgressFormat format, int knownTotal, string logPath)
        {
            info = new ProcessStartInfo(file, arguments);
            info.WorkingDirectory = workingDirectory;
            info.UseShellExecute = false;
            info.CreateNoWindow = true;
            info.RedirectStandardOutput = true;
            info.RedirectStandardError = true;
            info.StandardOutputEncoding = Encoding.UTF8;
            info.StandardErrorEncoding = Encoding.UTF8;
            if (environment != null)
                foreach (var pair in environment)
                {
                    if (pair.Value == null) info.EnvironmentVariables.Remove(pair.Key);
                    else info.EnvironmentVariables[pair.Key] = pair.Value;
                }
            this.format = format;
            this.knownTotal = knownTotal;
            this.logPath = string.IsNullOrEmpty(logPath) ? null : logPath;
        }

        public int ExitCode { get; private set; }
        /// The step number bootstrap reports with its fraction (Events format).
        public int Step { get { return step; } }
        /// Standard output lines that were not progress, for the caller's JSON result.
        public string ResultText { get { lock (lines) { return result.ToString(); } } }
        public string[] Tail { get { lock (lines) { var copy = new string[tail.Count]; tail.CopyTo(copy, 0); return copy; } } }
        /// Cargo (before it compiles): package entries looked up on crates.io so far.
        public long Fetched { get { return Interlocked.Read(ref fetched); } }
        /// Cargo: crates downloaded so far.
        public long Downloaded { get { return Interlocked.Read(ref downloaded); } }
        /// Cargo: crates still to download, or -1 before it starts downloading.
        public long DownloadsLeft { get { return Interlocked.Read(ref downloadsLeft); } }

        protected override void Execute()
        {
            process = Process.Start(info);
            var outThread = new Thread(delegate () { SafePump(process.StandardOutput, true); });
            var errThread = new Thread(delegate () { SafePump(process.StandardError, false); });
            outThread.IsBackground = errThread.IsBackground = true;
            outThread.Start(); errThread.Start();
            while (!process.WaitForExit(200))
            {
                if (Cancelled) { KillTree(process.Id); throw new OperationCanceledException(); }
            }
            outThread.Join(); errThread.Join();
            ExitCode = process.ExitCode;
            if (ExitCode != 0) Fail(LastProblem());
        }

        public override void Cancel()
        {
            base.Cancel();
            try { if (process != null && !process.HasExited) KillTree(process.Id); } catch { }
        }

        private static void KillTree(int id)
        {
            var kill = Process.Start(new ProcessStartInfo(Path.Combine(Environment.SystemDirectory, "taskkill.exe"), "/PID " + id + " /T /F") { CreateNoWindow = true, UseShellExecute = false });
            if (kill != null) kill.WaitForExit(5000);
        }

        // A reader thread must never end the process: an exception there is unhandled.
        // After one, it still drains the pipe, or the child would block on a full pipe
        // and never exit.
        private void SafePump(StreamReader reader, bool stdout)
        {
            try { Pump(reader, stdout); }
            catch (Exception e)
            {
                try { Handle("Setup could not read a line: " + e.Message, false); } catch { }
                try { var rest = new char[4096]; while (reader.Read(rest, 0, rest.Length) > 0) { } } catch { }
            }
        }

        private void Pump(StreamReader reader, bool stdout)
        {
            var line = new StringBuilder();
            var buffer = new char[4096];
            int count;
            while ((count = reader.Read(buffer, 0, buffer.Length)) > 0)
            {
                for (int i = 0; i < count; i++)
                {
                    char c = buffer[i];
                    if (c == '\n' || c == '\r') { if (line.Length > 0) Handle(line.ToString(), stdout); line.Clear(); }
                    else if (c == '\b') { if (line.Length > 0) Handle(line.ToString(), stdout); line.Clear(); }
                    else if (line.Length < 16384) line.Append(c);
                }
            }
            if (line.Length > 0) Handle(line.ToString(), stdout);
        }

        private void Handle(string text, bool stdout)
        {
            bool progress = Parse(text);
            lock (lines)
            {
                if (stdout && !progress && result.Length < (1 << 20)) result.AppendLine(text);
                if (!progress)
                {
                    tail.AddLast(text.Length > 2000 ? text.Substring(0, 2000) : text);
                    if (tail.Count > 60) tail.RemoveFirst();
                }
                if (logPath != null)
                {
                    try
                    {
                        var file = new FileInfo(logPath);
                        if (!file.Exists || file.Length < 2 * 1024 * 1024) File.AppendAllText(logPath, text + Environment.NewLine, Encoding.UTF8);
                    }
                    catch (IOException) { }
                }
            }
        }

        private bool Parse(string text)
        {
            switch (format)
            {
                case ProgressFormat.Cargo:
                {
                    var fetch = CargoFetch.Match(text);
                    if (fetch.Success)
                    {
                        long n = long.Parse(fetch.Groups[1].Value);
                        long seen;
                        while (n > (seen = Interlocked.Read(ref fetched)) && Interlocked.CompareExchange(ref fetched, n, seen) != seen) { }
                        return true;
                    }
                    var left = CargoDownloading.Match(text);
                    if (left.Success) { Interlocked.Exchange(ref downloadsLeft, long.Parse(left.Groups[1].Value)); return true; }
                    if (CargoDownloaded.IsMatch(text)) { Interlocked.Increment(ref downloaded); return true; }
                    var m = CargoUnits.Match(text);
                    if (!m.Success) return false;
                    Report(long.Parse(m.Groups[1].Value), long.Parse(m.Groups[2].Value), m.Groups[3].Success ? m.Groups[3].Value.Trim() : "");
                    return true;
                }
                case ProgressFormat.Rustup:
                    if (text.IndexOf("installing component", StringComparison.OrdinalIgnoreCase) < 0) return false;
                    units++;
                    Report(Math.Min(units, knownTotal), knownTotal, null);
                    return true;
                case ProgressFormat.Startup:
                    // Only the server's stderr thread sees these lines.
                    if (!text.StartsWith("startup: ", StringComparison.Ordinal)) return false;
                    units++;
                    Report(Math.Min(units, knownTotal), knownTotal, null);
                    return true;
                case ProgressFormat.Events:
                {
                    string json = text.StartsWith("CRUCYSIAN_PROGRESS ") ? text.Substring(19) : text;
                    if (!json.StartsWith("{") || (json.IndexOf("\"type\":\"progress\"", StringComparison.Ordinal) < 0 && !text.StartsWith("CRUCYSIAN_PROGRESS "))) return false;
                    var label = LabelField.Match(json);
                    string labelText = label.Success ? Regex.Unescape(label.Groups[1].Value) : null;
                    var s = StepField.Match(json);
                    if (s.Success) step = int.Parse(s.Groups[1].Value);
                    var f = FractionField.Match(json);
                    if (f.Success)
                    {
                        double value = double.Parse(f.Groups[1].Value, CultureInfo.InvariantCulture);
                        Report((long)Math.Round(Math.Max(0, Math.Min(1, value)) * 1000000), 1000000, labelText);
                        return true;
                    }
                    long done = -1, total = -1;
                    foreach (Match m in Number.Matches(json))
                    {
                        if (m.Groups[1].Value == "completed") done = long.Parse(m.Groups[2].Value);
                        else total = long.Parse(m.Groups[2].Value);
                    }
                    if (done >= 0 && total > 0) Report(Math.Min(done, total), total, labelText);
                    return true;
                }
                default:
                    return false;
            }
        }

        private string LastProblem()
        {
            string[] seen = Tail;
            for (int i = seen.Length - 1; i >= 0; i--)
            {
                string t = seen[i].Trim();
                if (t.StartsWith("Error: ")) return t.Substring(7);
                if (t.StartsWith("error")) return t;
            }
            return "A setup step stopped with code " + ExitCode + ".";
        }
    }

    /// Small Windows calls. None of them changes a system setting.
    public static class Native
    {
        [DllImport("user32.dll")] private static extern bool SetProcessDpiAwarenessContext(IntPtr value);
        [DllImport("kernel32.dll")] private static extern uint SetThreadExecutionState(uint flags);
        [DllImport("dwmapi.dll")] private static extern int DwmSetWindowAttribute(IntPtr hwnd, int attribute, ref int value, int size);
        [DllImport("kernel32.dll")] private static extern uint GetACP();
        [DllImport("kernel32.dll")] private static extern bool GetPhysicallyInstalledSystemMemory(out ulong kilobytes);
        [DllImport("kernel32.dll")] private static extern IntPtr GetCurrentProcess();
        [DllImport("kernel32.dll")] private static extern bool IsWow64Process2(IntPtr process, out ushort processMachine, out ushort nativeMachine);
        [DllImport("user32.dll")] private static extern bool SetForegroundWindow(IntPtr hwnd);
        [DllImport("user32.dll")] private static extern bool ShowWindow(IntPtr hwnd, int command);

        /// Per-monitor DPI v2, before the first window. Returns false on Windows
        /// builds without it (the window is then system-DPI scaled).
        public static bool UsePerMonitorDpi()
        {
            try { return SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch (EntryPointNotFoundException) { return false; }
        }

        /// Keeps the PC awake while a task runs; false lets it sleep again.
        public static void KeepAwake(bool on)
        {
            const uint Continuous = 0x80000000, System = 0x00000001;
            SetThreadExecutionState(on ? Continuous | System : Continuous);
        }

        /// Windows 11 rounded corners for this window (ignored on Windows 10).
        public static void RoundCorners(IntPtr hwnd)
        {
            int round = 2;
            try { DwmSetWindowAttribute(hwnd, 33, ref round, 4); } catch (DllNotFoundException) { }
        }

        [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern IntPtr FindWindow(string className, string title);

        public static void BringForward(IntPtr hwnd) { ShowWindow(hwnd, 9); SetForegroundWindow(hwnd); }

        /// Brings an already open Setup window forward (a second Setup.bat does this).
        public static bool BringForward(string title)
        {
            IntPtr hwnd = FindWindow(null, title);
            if (hwnd == IntPtr.Zero) return false;
            BringForward(hwnd);
            return true;
        }

        /// True when the text survives the system ANSI code page that MinGW tools use
        /// (GetACP: the "language for non-Unicode programs", not the user's region).
        public static bool IsAnsi(string text)
        {
            var ansi = Encoding.GetEncoding((int)GetACP(), EncoderFallback.ExceptionFallback, DecoderFallback.ExceptionFallback);
            try { ansi.GetBytes(text); return true; } catch (EncoderFallbackException) { return false; }
        }

        public static double InstalledMemoryGb()
        {
            ulong kb;
            return GetPhysicallyInstalledSystemMemory(out kb) ? kb / 1048576.0 : 0;
        }

        /// The machine's own architecture: "x64", "arm64" or "x86".
        public static string NativeMachine()
        {
            try
            {
                ushort process, native;
                if (IsWow64Process2(GetCurrentProcess(), out process, out native))
                    return native == 0xAA64 ? "arm64" : native == 0x8664 ? "x64" : "x86";
            }
            catch (EntryPointNotFoundException) { }
            return Environment.Is64BitOperatingSystem ? "x64" : "x86";
        }

        public static long FreeBytes(string path)
        {
            return new DriveInfo(Path.GetPathRoot(Path.GetFullPath(path))).AvailableFreeSpace;
        }

        /// The modern Windows folder picker. Returns null when the user cancels.
        public static string PickFolder(IntPtr owner, string title)
        {
            var dialog = (IFileOpenDialog)new FileOpenDialogCom();
            try
            {
                uint options;
                dialog.GetOptions(out options);
                dialog.SetOptions(options | 0x20 /* PICKFOLDERS */ | 0x40 /* FORCEFILESYSTEM */ | 0x800 /* PATHMUSTEXIST */);
                dialog.SetTitle(title);
                int hr = dialog.Show(owner);
                if (hr != 0) return null;
                IShellItem item;
                dialog.GetResult(out item);
                string path;
                item.GetDisplayName(0x80058000 /* SIGDN_FILESYSPATH */, out path);
                return path;
            }
            finally { Marshal.ReleaseComObject(dialog); }
        }

        [ComImport, Guid("DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7")]
        private class FileOpenDialogCom { }

        [ComImport, Guid("42f85136-db7e-439c-85f1-e4075d135fc8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        private interface IFileOpenDialog
        {
            [PreserveSig] int Show(IntPtr parent);
            void SetFileTypes(uint count, IntPtr specs);
            void SetFileTypeIndex(uint index);
            void GetFileTypeIndex(out uint index);
            void Advise(IntPtr events, out uint cookie);
            void Unadvise(uint cookie);
            void SetOptions(uint options);
            void GetOptions(out uint options);
            void SetDefaultFolder(IShellItem item);
            void SetFolder(IShellItem item);
            void GetFolder(out IShellItem item);
            void GetCurrentSelection(out IShellItem item);
            void SetFileName([MarshalAs(UnmanagedType.LPWStr)] string name);
            void GetFileName([MarshalAs(UnmanagedType.LPWStr)] out string name);
            void SetTitle([MarshalAs(UnmanagedType.LPWStr)] string title);
            void SetOkButtonLabel([MarshalAs(UnmanagedType.LPWStr)] string text);
            void SetFileNameLabel([MarshalAs(UnmanagedType.LPWStr)] string text);
            void GetResult(out IShellItem item);
            void AddPlace(IShellItem item, int place);
            void SetDefaultExtension([MarshalAs(UnmanagedType.LPWStr)] string extension);
            void Close(int hr);
            void SetClientGuid(ref Guid guid);
            void ClearClientData();
            void SetFilter(IntPtr filter);
            void GetResults(out IntPtr items);
            void GetSelectedItems(out IntPtr items);
        }

        [ComImport, Guid("43826D1E-E718-42EE-BC55-A1E261C37BFE"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        private interface IShellItem
        {
            void BindToHandler(IntPtr bindContext, ref Guid handler, ref Guid interfaceId, out IntPtr result);
            void GetParent(out IShellItem parent);
            void GetDisplayName(uint kind, [MarshalAs(UnmanagedType.LPWStr)] out string name);
            void GetAttributes(uint mask, out uint attributes);
            void Compare(IShellItem other, uint hint, out int order);
        }
    }

    /// Display helpers for bindings made in code (the XAML cannot name a cached assembly).
    public sealed class PercentText : System.Windows.Data.IValueConverter
    {
        public object Convert(object value, Type targetType, object parameter, CultureInfo culture)
        {
            return Math.Floor(Math.Max(0, Math.Min(1, (double)value)) * 100).ToString("0", CultureInfo.InvariantCulture);
        }
        public object ConvertBack(object value, Type targetType, object parameter, CultureInfo culture) { return null; }
    }

    /// Dash offset that shows the measured fraction of a ring whose dash and gap are
    /// both one full circumference (in stroke-thickness units).
    public sealed class RingOffset : System.Windows.Data.IValueConverter
    {
        public double Circumference;

        /// The ring's length in stroke-thickness units: its geometry, flattened.
        public static double Units(System.Windows.Shapes.Path ring)
        {
            var flat = ring.Data.GetFlattenedPathGeometry(0.01, System.Windows.Media.ToleranceType.Absolute);
            double length = 0;
            foreach (var figure in flat.Figures)
            {
                var last = figure.StartPoint;
                foreach (var segment in figure.Segments)
                {
                    var poly = segment as System.Windows.Media.PolyLineSegment;
                    if (poly != null) foreach (var point in poly.Points) { length += (point - last).Length; last = point; }
                    var line = segment as System.Windows.Media.LineSegment;
                    if (line != null) { length += (line.Point - last).Length; last = line.Point; }
                }
                if (figure.IsClosed) length += (figure.StartPoint - last).Length;
            }
            return length / ring.StrokeThickness;
        }
        public object Convert(object value, Type targetType, object parameter, CultureInfo culture)
        {
            double p = Math.Max(0, Math.Min(1, (double)value));
            return Circumference * (1 - p);
        }
        public object ConvertBack(object value, Type targetType, object parameter, CultureInfo culture) { return null; }
    }

    /// Linear map value -> a + b * value (gate core brightness follows progress).
    public sealed class Linear : System.Windows.Data.IValueConverter
    {
        public double A;
        public double B;
        public object Convert(object value, Type targetType, object parameter, CultureInfo culture) { return A + B * Math.Max(0, Math.Min(1, (double)value)); }
        public object ConvertBack(object value, Type targetType, object parameter, CultureInfo culture) { return null; }
    }
}
