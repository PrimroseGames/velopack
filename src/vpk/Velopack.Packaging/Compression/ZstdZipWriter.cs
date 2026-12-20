#nullable enable
using System.Buffers;
using System.Buffers.Binary;
using System.IO.Compression;
using System.IO.Hashing;
using System.Runtime.ExceptionServices;
using System.Security.Cryptography;
using System.Text;
using Velopack.Util;
using ZstdSharp;
using ZstdSharp.Unsafe;

namespace Velopack.Packaging.Compression;

/// <summary>
/// Compresses entries on a pool of workers and writes them to the zip in the order given. Workers claim entries in order and
/// reserve their estimated memory from a budget in that same order, so the writer, which releases it, can never be starved.
/// </summary>
internal sealed class ZstdZipWriter
{
    private const int IoChunk = 1 << 20;
    private const ushort Utf8Flag = 0x0800;
    private const ushort DosDate1980 = (1 << 5) | 1;
    private static readonly byte[] EmptyDeflate = [0x03, 0x00];

    private readonly string _outputFile;
    private readonly ZstdZipWriterOptions _options;
    private readonly Action<int> _progress;
    private readonly CancellationToken _userCancel;
    private readonly Job[] _jobs;
    private readonly long _budget;
    private readonly long _largeEntryCharge;
    private readonly int _largeEntryWorkers;
    private readonly bool _writeManifest;

    private readonly object _gate = new();
    private readonly CancellationTokenSource _failCts;
    private long _available;
    private int _next;
    private int _acquireTurn;
    private ExceptionDispatchInfo? _firstError;
    private string? _tempDir;

    public ZstdZipWriter(string outputFile, IReadOnlyList<ZstdZipEntry> entries, ZstdZipWriterOptions options, Action<int>? progress,
        bool writeManifest, CancellationToken cancelToken)
    {
        _writeManifest = writeManifest;
        if (options.Level < Compressor.MinCompressionLevel || options.Level > Compressor.MaxCompressionLevel || options.Level == 0) {
            throw new ArgumentOutOfRangeException(nameof(options), $"Zstd level {options.Level} is not supported.");
        }

        _outputFile = Path.GetFullPath(outputFile);
        _options = options;
        _progress = progress ?? (_ => { });
        _userCancel = cancelToken;
        _failCts = CancellationTokenSource.CreateLinkedTokenSource(cancelToken);
        _budget = Math.Max(options.MemoryBudget, 1);
        _available = _budget;
        _largeEntryCharge = Math.Min(_budget, 256L << 20);
        _largeEntryWorkers = Math.Clamp(Math.Max(options.MaxParallelism, 1) / 2, 1, 8);

        var names = new HashSet<string>(StringComparer.Ordinal);
        _jobs = new Job[entries.Count];
        for (int i = 0; i < entries.Count; i++) {
            var e = entries[i];
            if (!names.Add(e.Name)) throw new ArgumentException($"Duplicate zip entry name '{e.Name}'.", nameof(entries));
            _jobs[i] = new Job(i, e);
        }
    }

    public void Run()
    {
        long totalBytes = 0;
        foreach (var job in _jobs) {
            job.ExpectedSize = job.Entry.RawSource is { } raw ? raw.Entry.CompressedSize
                : job.Entry.Data?.LongLength ?? (job.Entry.SourcePath != null ? new FileInfo(job.Entry.SourcePath).Length : 0);
            job.Charge = Math.Min(_budget, EstimateCharge(job));
            totalBytes += job.ExpectedSize;
        }

        var workerCount = Math.Clamp(_options.MaxParallelism, 1, Math.Max(_jobs.Length, 1));
        var workers = new Task[workerCount];
        for (int i = 0; i < workerCount; i++) {
            workers[i] = Task.Factory.StartNew(WorkerLoop, CancellationToken.None, TaskCreationOptions.LongRunning, TaskScheduler.Default);
        }

        bool success = false;
        try {
            Directory.CreateDirectory(Path.GetDirectoryName(_outputFile)!);
            using (var output = new FileStream(_outputFile, FileMode.Create, FileAccess.ReadWrite, FileShare.None, IoChunk)) {
                var central = new List<CentralRecord>(_jobs.Length);
                long written = 0;
                int lastPercent = -1;
                foreach (var job in _jobs) {
                    job.Done.Wait(_failCts.Token);
                    job.Error?.Throw();
                    central.Add(WriteEntry(output, job));
                    ReleaseJob(job);

                    written += job.ExpectedSize;
                    var percent = totalBytes == 0 ? 100 : (int) (written * 100 / totalBytes);
                    if (percent != lastPercent) {
                        lastPercent = percent;
                        _progress(percent);
                    }
                }

                if (_writeManifest) central.Add(WriteManifest(output));
                WriteCentralDirectory(output, central);
                output.Flush(true);
            }

            success = true;
        } catch (OperationCanceledException) when (_firstError != null && !_userCancel.IsCancellationRequested) {
            _firstError.Throw();
        } finally {
            if (!success) Fail(null);
            try { Task.WaitAll(workers); } catch { }
            foreach (var job in _jobs) ReleaseJob(job);
            if (_tempDir != null) {
                try { Directory.Delete(_tempDir, true); } catch { }
            }

            if (!success) {
                try { File.Delete(_outputFile); } catch { }
            }

            _failCts.Dispose();
        }

        _progress(100);
    }

    private long EstimateCharge(Job job)
    {
        var e = job.Entry;
        if (e.IsDirectory || e.RawSource != null || e.StoredOnly) return 0;
        var size = job.ExpectedSize;
        if (e.Data != null) {
            return size <= int.MaxValue / 2 ? Compressor.GetCompressBound((int) size) : _largeEntryCharge;
        }

        if (size > _options.LargeEntryThreshold) return _largeEntryCharge;
        return size + Compressor.GetCompressBound((int) size);
    }

    private void Fail(Exception? ex)
    {
        lock (_gate) {
            if (ex != null && _firstError == null) _firstError = ExceptionDispatchInfo.Capture(ex);
            Monitor.PulseAll(_gate);
        }

        try { _failCts.Cancel(); } catch (ObjectDisposedException) { }
    }

    private void WorkerLoop()
    {
        var state = new WorkerState(_options.Level);
        try {
            while (true) {
                Job job;
                lock (_gate) {
                    if (_failCts.IsCancellationRequested || _next >= _jobs.Length) return;
                    job = _jobs[_next++];
                    while (!_failCts.IsCancellationRequested && (_acquireTurn != job.Index || _available < job.Charge)) {
                        Monitor.Wait(_gate);
                    }

                    if (_failCts.IsCancellationRequested) return;
                    _available -= job.Charge;
                    job.Reserved = true;
                    _acquireTurn++;
                    Monitor.PulseAll(_gate);
                }

                try {
                    Process(job, state);
                } catch (Exception ex) {
                    job.Error = ExceptionDispatchInfo.Capture(ex);
                    Fail(ex);
                } finally {
                    job.Done.Set();
                }
            }
        } finally {
            state.Dispose();
        }
    }

    private void ReleaseJob(Job job)
    {
        lock (_gate) {
            if (job.Reserved) {
                job.Reserved = false;
                _available += job.Charge;
                Monitor.PulseAll(_gate);
            }

            if (job.Buffer != null && job.BufferPooled) ArrayPool<byte>.Shared.Return(job.Buffer);
            job.Buffer = null;
            job.BufferPooled = false;
        }

        if (job.TempFile != null) {
            try { File.Delete(job.TempFile); } catch { }
            job.TempFile = null;
        }
    }

    private void Process(Job job, WorkerState state)
    {
        var entry = job.Entry;
        bool deflate = ZstdZip.RequiresDeflate(entry.Name);

        if (entry.RawSource is { } raw) {
            ValidateRawMethod(raw.Entry, deflate);
            job.Method = raw.Entry.Method;
            job.Crc = raw.Entry.Crc;
            job.CompressedSize = raw.Entry.CompressedSize;
            job.UncompressedSize = raw.Entry.UncompressedSize;
            return;
        }

        if (entry.IsDirectory) {
            SetResult(job, deflate ? ZstdZip.MethodDeflate : ZstdZip.MethodStored, deflate ? EmptyDeflate : [], 0, false, 0, 0);
            return;
        }

        job.InManifest = _writeManifest && entry.Name.StartsWith("lib/app/", StringComparison.Ordinal);

        if (entry.Data != null) {
            if (entry.Data.LongLength > int.MaxValue / 2) throw new ArgumentException($"In-memory entry '{entry.Name}' is too large.");
            CompressInMemory(job, state, entry.Data, entry.Data.Length, false, deflate);
            return;
        }

        using var source = new FileStream(entry.SourcePath!, FileMode.Open, FileAccess.Read, FileShare.Read, 1, FileOptions.SequentialScan);
        var length = source.Length;
        if (length != job.ExpectedSize) throw ChangedWhilePackaging(entry);

        if (entry.StoredOnly) {
            StoreFromSource(job, source, length);
            return;
        }

        if (length > _options.LargeEntryThreshold) {
            CompressToTempFile(job, source, length, deflate);
            return;
        }

        var input = length == 0 ? [] : ArrayPool<byte>.Shared.Rent((int) length);
        try {
            source.ReadExactly(input, 0, (int) length);
            if (source.ReadByte() != -1) throw ChangedWhilePackaging(entry);
        } catch {
            if (input.Length > 0) ArrayPool<byte>.Shared.Return(input);
            throw;
        }

        CompressInMemory(job, state, input, (int) length, input.Length > 0, deflate);
    }

    private void CompressInMemory(Job job, WorkerState state, byte[] input, int length, bool inputPooled, bool deflate)
    {
        try {
            var crc = Crc32.HashToUInt32(input.AsSpan(0, length));
            if (job.InManifest) job.Sha256 = SHA256.HashData(input.AsSpan(0, length));

            if (deflate) {
                if (length == 0) {
                    SetResult(job, ZstdZip.MethodDeflate, EmptyDeflate, EmptyDeflate.Length, false, 0, 0);
                    return;
                }

                var ms = new MemoryStream();
                using (var ds = new DeflateStream(ms, CompressionLevel.Optimal, leaveOpen: true)) {
                    ds.Write(input, 0, length);
                }

                SetResult(job, ZstdZip.MethodDeflate, ms.GetBuffer(), (int) ms.Length, false, crc, length);
                return;
            }

            if (length == 0) {
                SetResult(job, ZstdZip.MethodStored, [], 0, false, 0, 0);
                return;
            }

            var output = ArrayPool<byte>.Shared.Rent(Compressor.GetCompressBound(length));
            int compressed;
            try {
                compressed = state.Compressor.Wrap(input.AsSpan(0, length), output);
            } catch {
                ArrayPool<byte>.Shared.Return(output);
                throw;
            }

            if (IsWorthCompressing(compressed, length)) {
                SetResult(job, ZstdZip.MethodZstd, output, compressed, true, crc, length);
            } else {
                ArrayPool<byte>.Shared.Return(output);
                SetResult(job, ZstdZip.MethodStored, input, length, inputPooled, crc, length);
                inputPooled = false;
            }
        } finally {
            if (inputPooled) ArrayPool<byte>.Shared.Return(input);
        }
    }

    private void CompressToTempFile(Job job, FileStream source, long length, bool deflate)
    {
        var tempFile = Path.Combine(GetTempDir(), job.Index.ToString() + ".tmp");
        job.TempFile = tempFile;
        var crc = new Crc32();
        using var sha = job.InManifest ? IncrementalHash.CreateHash(HashAlgorithmName.SHA256) : null;
        var buffer = ArrayPool<byte>.Shared.Rent(IoChunk);
        long read = 0;
        bool abandoned = false;
        long compressedLength;

        try {
            using (var temp = new FileStream(tempFile, FileMode.CreateNew, FileAccess.Write, FileShare.None, IoChunk)) {
                Stream encoder;
                if (deflate) {
                    encoder = new DeflateStream(temp, CompressionLevel.Optimal, leaveOpen: true);
                } else {
                    var cs = new CompressionStream(temp, _options.Level, IoChunk, leaveOpen: true);
                    cs.SetParameter(ZSTD_cParameter.ZSTD_c_nbWorkers, _largeEntryWorkers);
                    cs.SetPledgedSrcSize((ulong) length);
                    encoder = cs;
                }

                using (encoder) {
                    int n;
                    while ((n = source.Read(buffer, 0, buffer.Length)) > 0) {
                        _failCts.Token.ThrowIfCancellationRequested();
                        read += n;
                        if (read > length) throw ChangedWhilePackaging(job.Entry);
                        crc.Append(buffer.AsSpan(0, n));
                        sha?.AppendData(buffer, 0, n);
                        if (abandoned) continue;
                        encoder.Write(buffer, 0, n);
                        // zstd output already past the stored threshold: finish reading for the CRC only
                        if (!deflate && !IsWorthCompressing(temp.Position, length)) abandoned = true;
                    }
                }

                compressedLength = temp.Position;
            }
        } finally {
            ArrayPool<byte>.Shared.Return(buffer);
        }

        if (read != length) throw ChangedWhilePackaging(job.Entry);
        var crcValue = crc.GetCurrentHashAsUInt32();
        if (sha != null) job.Sha256 = sha.GetHashAndReset();

        if (deflate) {
            SetTempResult(job, ZstdZip.MethodDeflate, compressedLength, crcValue, length);
        } else if (!abandoned && IsWorthCompressing(compressedLength, length)) {
            SetTempResult(job, ZstdZip.MethodZstd, compressedLength, crcValue, length);
        } else {
            File.Delete(tempFile);
            job.TempFile = null;
            job.StoreFromSource = true;
            job.Method = ZstdZip.MethodStored;
            job.Crc = crcValue;
            job.UncompressedSize = length;
            job.CompressedSize = length;
        }
    }

    private void StoreFromSource(Job job, FileStream source, long length)
    {
        var crc = new Crc32();
        var buffer = ArrayPool<byte>.Shared.Rent(IoChunk);
        long read = 0;
        try {
            int n;
            while ((n = source.Read(buffer, 0, buffer.Length)) > 0) {
                _failCts.Token.ThrowIfCancellationRequested();
                read += n;
                if (read > length) throw ChangedWhilePackaging(job.Entry);
                crc.Append(buffer.AsSpan(0, n));
            }
        } finally {
            ArrayPool<byte>.Shared.Return(buffer);
        }

        if (read != length) throw ChangedWhilePackaging(job.Entry);
        job.StoreFromSource = true;
        job.Method = ZstdZip.MethodStored;
        job.Crc = crc.GetCurrentHashAsUInt32();
        job.UncompressedSize = length;
        job.CompressedSize = length;
    }

    private static void ValidateRawMethod(ZstdZipReader.CentralEntry entry, bool deflate)
    {
        if ((entry.Flags & 1) != 0) throw new InvalidDataException($"Zip entry '{entry.Name}' is encrypted.");
        bool ok = deflate
            ? entry.Method == ZstdZip.MethodDeflate
            : entry.Method == ZstdZip.MethodZstd || entry.Method == ZstdZip.MethodStored;
        if (!ok) throw new InvalidDataException($"Zip entry '{entry.Name}' uses compression method {entry.Method}, which a package entry of that name may not use.");
    }

    private CentralRecord WriteManifest(FileStream output)
    {
        var files = new List<FileManifestEntry>();
        foreach (var job in _jobs) {
            if (!job.InManifest) continue;
            var hash = job.Sha256 ?? throw new InvalidOperationException($"No hash was taken for '{job.Entry.Name}'.");
            files.Add(new FileManifestEntry(job.Entry.Name.Substring("lib/app/".Length), job.UncompressedSize, FileManifest.ToHex(hash)));
        }

        var manifest = FileManifest.Create(files);
        var manifestJob = new Job(_jobs.Length, ZstdZipEntry.FromBytes(FileManifest.EntryName, manifest.Bytes));
        using var state = new WorkerState(_options.Level);
        try {
            CompressInMemory(manifestJob, state, manifest.Bytes, manifest.Bytes.Length, false, ZstdZip.RequiresDeflate(FileManifest.EntryName));
            return WriteEntry(output, manifestJob);
        } finally {
            ReleaseJob(manifestJob);
        }
    }

    private static bool IsWorthCompressing(long compressed, long uncompressed) => compressed * 50 < uncompressed * 49;

    private static void SetResult(Job job, ushort method, byte[] buffer, int dataLength, bool pooled, uint crc, long uncompressed)
    {
        job.Method = method;
        job.Buffer = buffer;
        job.BufferPooled = pooled;
        job.CompressedSize = dataLength;
        job.Crc = crc;
        job.UncompressedSize = uncompressed;
    }

    private static void SetTempResult(Job job, ushort method, long compressed, uint crc, long uncompressed)
    {
        job.Method = method;
        job.CompressedSize = compressed;
        job.Crc = crc;
        job.UncompressedSize = uncompressed;
    }

    private string GetTempDir()
    {
        lock (_gate) {
            if (_tempDir == null) {
                _tempDir = Path.Combine(TempUtil.GetDefaultTempBaseDirectory(), "zstdzip_" + Guid.NewGuid().ToString("N"));
                Directory.CreateDirectory(_tempDir);
            }

            return _tempDir;
        }
    }

    private static IOException ChangedWhilePackaging(ZstdZipEntry entry) =>
        new($"'{entry.SourcePath}' changed while it was being packaged.");

    private CentralRecord WriteEntry(FileStream output, Job job)
    {
        var name = Encoding.UTF8.GetBytes(job.Entry.Name);
        var offset = output.Position;
        var t = _options.Zip64Threshold;
        bool zip64Sizes = job.UncompressedSize >= t || job.CompressedSize >= t;
        bool zip64 = zip64Sizes || offset >= t;
        ushort version = GetVersionNeeded(job.Method, zip64);

        Span<byte> header = stackalloc byte[30 + 20];
        BinaryPrimitives.WriteUInt32LittleEndian(header[0..], 0x04034b50);
        BinaryPrimitives.WriteUInt16LittleEndian(header[4..], version);
        BinaryPrimitives.WriteUInt16LittleEndian(header[6..], Utf8Flag);
        BinaryPrimitives.WriteUInt16LittleEndian(header[8..], job.Method);
        BinaryPrimitives.WriteUInt16LittleEndian(header[10..], 0);
        BinaryPrimitives.WriteUInt16LittleEndian(header[12..], DosDate1980);
        BinaryPrimitives.WriteUInt32LittleEndian(header[14..], job.Crc);
        BinaryPrimitives.WriteUInt32LittleEndian(header[18..], zip64Sizes ? uint.MaxValue : (uint) job.CompressedSize);
        BinaryPrimitives.WriteUInt32LittleEndian(header[22..], zip64Sizes ? uint.MaxValue : (uint) job.UncompressedSize);
        BinaryPrimitives.WriteUInt16LittleEndian(header[26..], (ushort) name.Length);
        BinaryPrimitives.WriteUInt16LittleEndian(header[28..], (ushort) (zip64Sizes ? 20 : 0));
        output.Write(header[..30]);
        output.Write(name);
        if (zip64Sizes) {
            // a local zip64 field carries both sizes
            var extra = header[30..];
            BinaryPrimitives.WriteUInt16LittleEndian(extra[0..], 0x0001);
            BinaryPrimitives.WriteUInt16LittleEndian(extra[2..], 16);
            BinaryPrimitives.WriteUInt64LittleEndian(extra[4..], (ulong) job.UncompressedSize);
            BinaryPrimitives.WriteUInt64LittleEndian(extra[12..], (ulong) job.CompressedSize);
            output.Write(extra);
        }

        var dataStart = output.Position;
        if (job.Entry.RawSource is { } raw) {
            using var zip = new FileStream(raw.ZipFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1, FileOptions.SequentialScan);
            zip.Position = ZstdZipReader.GetDataOffset(zip, raw.Entry);
            CopyExactly(zip, output, raw.Entry.CompressedSize, null);
        } else if (job.Buffer != null) {
            output.Write(job.Buffer, 0, (int) job.CompressedSize);
        } else if (job.TempFile != null) {
            using var temp = new FileStream(job.TempFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1, FileOptions.SequentialScan);
            CopyExactly(temp, output, job.CompressedSize, null);
        } else if (job.StoreFromSource) {
            using var source = new FileStream(job.Entry.SourcePath!, FileMode.Open, FileAccess.Read, FileShare.Read, 1, FileOptions.SequentialScan);
            if (source.Length != job.UncompressedSize) throw ChangedWhilePackaging(job.Entry);
            var crc = new Crc32();
            CopyExactly(source, output, job.UncompressedSize, crc);
            if (crc.GetCurrentHashAsUInt32() != job.Crc) throw ChangedWhilePackaging(job.Entry);
        } else if (job.CompressedSize != 0) {
            throw new InvalidOperationException($"No data for zip entry '{job.Entry.Name}'.");
        }

        if (output.Position - dataStart != job.CompressedSize) {
            throw new InvalidOperationException($"Wrote the wrong number of bytes for zip entry '{job.Entry.Name}'.");
        }

        return new CentralRecord(name, job.Method, version, job.Crc, job.CompressedSize, job.UncompressedSize, offset, GetExternalAttributes(job.Entry));
    }

    private static void CopyExactly(Stream source, Stream destination, long count, Crc32? crc)
    {
        var buffer = ArrayPool<byte>.Shared.Rent(IoChunk);
        try {
            long remaining = count;
            while (remaining > 0) {
                int n = source.Read(buffer, 0, (int) Math.Min(buffer.Length, remaining));
                if (n == 0) throw new EndOfStreamException();
                crc?.Append(buffer.AsSpan(0, n));
                destination.Write(buffer, 0, n);
                remaining -= n;
            }
        } finally {
            ArrayPool<byte>.Shared.Return(buffer);
        }
    }

    private static ushort GetVersionNeeded(ushort method, bool zip64)
    {
        ushort version = method switch {
            ZstdZip.MethodZstd => 63,
            ZstdZip.MethodDeflate => 20,
            _ => 10,
        };
        return zip64 ? Math.Max(version, (ushort) 45) : version;
    }

    private static uint GetExternalAttributes(ZstdZipEntry entry)
    {
        if (entry.UnixMode is not { } mode) return entry.IsDirectory ? 0x10u : 0u;
        const int S_IFREG = 0x8000, S_IFDIR = 0x4000;
        var full = (mode & 0xFFF) | (entry.IsDirectory ? S_IFDIR : S_IFREG);
        return ((uint) full << 16) | (entry.IsDirectory ? 0x10u : 0u);
    }

    private void WriteCentralDirectory(FileStream output, List<CentralRecord> records)
    {
        var t = _options.Zip64Threshold;
        bool unix = records.Count > 0 && _jobs.Any(j => j.Entry.UnixMode != null);
        ushort madeBy = (ushort) ((unix ? 3 : 0) << 8 | 63);
        var cdStart = output.Position;
        Span<byte> buf = stackalloc byte[46 + 28];

        foreach (var r in records) {
            bool zU = r.UncompressedSize >= t, zC = r.CompressedSize >= t, zO = r.Offset >= t;
            int extraLen = (zU || zC || zO) ? 4 + (zU ? 8 : 0) + (zC ? 8 : 0) + (zO ? 8 : 0) : 0;

            BinaryPrimitives.WriteUInt32LittleEndian(buf[0..], 0x02014b50);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[4..], madeBy);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[6..], r.Version);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[8..], Utf8Flag);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[10..], r.Method);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[12..], 0);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[14..], DosDate1980);
            BinaryPrimitives.WriteUInt32LittleEndian(buf[16..], r.Crc);
            BinaryPrimitives.WriteUInt32LittleEndian(buf[20..], zC ? uint.MaxValue : (uint) r.CompressedSize);
            BinaryPrimitives.WriteUInt32LittleEndian(buf[24..], zU ? uint.MaxValue : (uint) r.UncompressedSize);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[28..], (ushort) r.Name.Length);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[30..], (ushort) extraLen);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[32..], 0);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[34..], 0);
            BinaryPrimitives.WriteUInt16LittleEndian(buf[36..], 0);
            BinaryPrimitives.WriteUInt32LittleEndian(buf[38..], r.ExternalAttributes);
            BinaryPrimitives.WriteUInt32LittleEndian(buf[42..], zO ? uint.MaxValue : (uint) r.Offset);
            output.Write(buf[..46]);
            output.Write(r.Name);

            if (extraLen > 0) {
                // central zip64 field: only the overflowing values, in this order
                var extra = buf[46..];
                int p = 4;
                BinaryPrimitives.WriteUInt16LittleEndian(extra[0..], 0x0001);
                BinaryPrimitives.WriteUInt16LittleEndian(extra[2..], (ushort) (extraLen - 4));
                if (zU) { BinaryPrimitives.WriteUInt64LittleEndian(extra[p..], (ulong) r.UncompressedSize); p += 8; }
                if (zC) { BinaryPrimitives.WriteUInt64LittleEndian(extra[p..], (ulong) r.CompressedSize); p += 8; }
                if (zO) { BinaryPrimitives.WriteUInt64LittleEndian(extra[p..], (ulong) r.Offset); p += 8; }
                output.Write(extra[..extraLen]);
            }
        }

        var cdSize = output.Position - cdStart;
        long count = records.Count;
        bool zCount = count >= _options.Zip64CountThreshold, zSize = cdSize >= t, zStart = cdStart >= t;

        Span<byte> end = stackalloc byte[56 + 20 + 22];
        if (zCount || zSize || zStart) {
            var zip64EocdOffset = output.Position;
            BinaryPrimitives.WriteUInt32LittleEndian(end[0..], 0x06064b50);
            BinaryPrimitives.WriteUInt64LittleEndian(end[4..], 44);
            BinaryPrimitives.WriteUInt16LittleEndian(end[12..], madeBy);
            BinaryPrimitives.WriteUInt16LittleEndian(end[14..], 45);
            BinaryPrimitives.WriteUInt32LittleEndian(end[16..], 0);
            BinaryPrimitives.WriteUInt32LittleEndian(end[20..], 0);
            BinaryPrimitives.WriteUInt64LittleEndian(end[24..], (ulong) count);
            BinaryPrimitives.WriteUInt64LittleEndian(end[32..], (ulong) count);
            BinaryPrimitives.WriteUInt64LittleEndian(end[40..], (ulong) cdSize);
            BinaryPrimitives.WriteUInt64LittleEndian(end[48..], (ulong) cdStart);

            BinaryPrimitives.WriteUInt32LittleEndian(end[56..], 0x07064b50);
            BinaryPrimitives.WriteUInt32LittleEndian(end[60..], 0);
            BinaryPrimitives.WriteUInt64LittleEndian(end[64..], (ulong) zip64EocdOffset);
            BinaryPrimitives.WriteUInt32LittleEndian(end[72..], 1);
            output.Write(end[..76]);
        }

        var eocd = end[76..];
        BinaryPrimitives.WriteUInt32LittleEndian(eocd[0..], 0x06054b50);
        BinaryPrimitives.WriteUInt16LittleEndian(eocd[4..], 0);
        BinaryPrimitives.WriteUInt16LittleEndian(eocd[6..], 0);
        BinaryPrimitives.WriteUInt16LittleEndian(eocd[8..], zCount ? ushort.MaxValue : (ushort) count);
        BinaryPrimitives.WriteUInt16LittleEndian(eocd[10..], zCount ? ushort.MaxValue : (ushort) count);
        BinaryPrimitives.WriteUInt32LittleEndian(eocd[12..], zSize ? uint.MaxValue : (uint) cdSize);
        BinaryPrimitives.WriteUInt32LittleEndian(eocd[16..], zStart ? uint.MaxValue : (uint) cdStart);
        BinaryPrimitives.WriteUInt16LittleEndian(eocd[20..], 0);
        output.Write(eocd);
    }

    private sealed class Job(int index, ZstdZipEntry entry)
    {
        public readonly int Index = index;
        public readonly ZstdZipEntry Entry = entry;
        public readonly ManualResetEventSlim Done = new(false);
        public long ExpectedSize;
        public long Charge;
        public bool Reserved;
        public ExceptionDispatchInfo? Error;

        public ushort Method;
        public uint Crc;
        public long UncompressedSize;
        public long CompressedSize;
        public byte[]? Buffer;
        public bool BufferPooled;
        public string? TempFile;
        public bool StoreFromSource;
        public bool InManifest;
        public byte[]? Sha256;
    }

    private sealed class WorkerState(int level) : IDisposable
    {
        private Compressor? _compressor;

        public Compressor Compressor => _compressor ??= new Compressor(level);

        public void Dispose() => _compressor?.Dispose();
    }

    private readonly record struct CentralRecord(
        byte[] Name,
        ushort Method,
        ushort Version,
        uint Crc,
        long CompressedSize,
        long UncompressedSize,
        long Offset,
        uint ExternalAttributes);
}
