#nullable enable
using System.Buffers;
using System.Buffers.Binary;
using System.IO.Compression;
using System.IO.Hashing;
using System.Runtime.ExceptionServices;
using System.Text;
using Velopack.Util;
using ZstdSharp;

namespace Velopack.Packaging.Compression;

internal static class ZstdZipReader
{
    private const int IoChunk = 1 << 20;

    internal readonly record struct CentralEntry(
        string Name,
        ushort Flags,
        ushort Method,
        uint Crc,
        long CompressedSize,
        long UncompressedSize,
        long LocalHeaderOffset,
        ushort VersionMadeBy = 0,
        uint ExternalAttributes = 0)
    {
        /// <summary>Unix permission bits, when the entry was made on a Unix host and records them.</summary>
        public int? UnixMode => (VersionMadeBy >> 8) == 3 && (ExternalAttributes >> 16) != 0 ? (int) ((ExternalAttributes >> 16) & 0xFFF) : null;
    }

    public static List<CentralEntry> ReadCentralDirectory(string zipFile)
    {
        using var fs = new FileStream(zipFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1);
        return ReadCentralDirectory(fs);
    }

    public static List<CentralEntry> ReadCentralDirectory(FileStream fs)
    {
        long length = fs.Length;
        int tailLength = (int) Math.Min(length, 22 + ushort.MaxValue + 20);
        var tail = new byte[tailLength];
        fs.Position = length - tailLength;
        fs.ReadExactly(tail);

        int eocd = -1;
        for (int i = tailLength - 22; i >= 0; i--) {
            if (BinaryPrimitives.ReadUInt32LittleEndian(tail.AsSpan(i)) == 0x06054b50
                && i + 22 + BinaryPrimitives.ReadUInt16LittleEndian(tail.AsSpan(i + 20)) == tailLength) {
                eocd = i;
                break;
            }
        }

        if (eocd < 0) throw new InvalidDataException("Not a zip file: end of central directory not found.");

        long count = BinaryPrimitives.ReadUInt16LittleEndian(tail.AsSpan(eocd + 10));
        long cdSize = BinaryPrimitives.ReadUInt32LittleEndian(tail.AsSpan(eocd + 12));
        long cdStart = BinaryPrimitives.ReadUInt32LittleEndian(tail.AsSpan(eocd + 16));

        if (eocd >= 20 && BinaryPrimitives.ReadUInt32LittleEndian(tail.AsSpan(eocd - 20)) == 0x07064b50) {
            long zip64EocdOffset = (long) BinaryPrimitives.ReadUInt64LittleEndian(tail.AsSpan(eocd - 20 + 8));
            var z = new byte[56];
            fs.Position = zip64EocdOffset;
            fs.ReadExactly(z);
            if (BinaryPrimitives.ReadUInt32LittleEndian(z) != 0x06064b50) {
                throw new InvalidDataException("Invalid zip64 end of central directory record.");
            }

            count = (long) BinaryPrimitives.ReadUInt64LittleEndian(z.AsSpan(32));
            cdSize = (long) BinaryPrimitives.ReadUInt64LittleEndian(z.AsSpan(40));
            cdStart = (long) BinaryPrimitives.ReadUInt64LittleEndian(z.AsSpan(48));
        }

        if (cdStart < 0 || cdSize < 0 || cdStart + cdSize > length || cdSize > int.MaxValue) {
            throw new InvalidDataException("Invalid zip central directory location.");
        }

        var cd = new byte[cdSize];
        fs.Position = cdStart;
        fs.ReadExactly(cd);

        var entries = new List<CentralEntry>((int) Math.Min(count, 1 << 20));
        int p = 0;
        for (long i = 0; i < count; i++) {
            if (p + 46 > cd.Length || BinaryPrimitives.ReadUInt32LittleEndian(cd.AsSpan(p)) != 0x02014b50) {
                throw new InvalidDataException("Invalid zip central directory entry.");
            }

            var rec = cd.AsSpan(p);
            ushort madeBy = BinaryPrimitives.ReadUInt16LittleEndian(rec[4..]);
            uint externalAttributes = BinaryPrimitives.ReadUInt32LittleEndian(rec[38..]);
            ushort flags = BinaryPrimitives.ReadUInt16LittleEndian(rec[8..]);
            ushort method = BinaryPrimitives.ReadUInt16LittleEndian(rec[10..]);
            uint crc = BinaryPrimitives.ReadUInt32LittleEndian(rec[16..]);
            long csize = BinaryPrimitives.ReadUInt32LittleEndian(rec[20..]);
            long usize = BinaryPrimitives.ReadUInt32LittleEndian(rec[24..]);
            int nameLen = BinaryPrimitives.ReadUInt16LittleEndian(rec[28..]);
            int extraLen = BinaryPrimitives.ReadUInt16LittleEndian(rec[30..]);
            int commentLen = BinaryPrimitives.ReadUInt16LittleEndian(rec[32..]);
            long offset = BinaryPrimitives.ReadUInt32LittleEndian(rec[42..]);
            if (p + 46 + nameLen + extraLen + commentLen > cd.Length) throw new InvalidDataException("Invalid zip central directory entry.");

            var name = Encoding.UTF8.GetString(rec.Slice(46, nameLen));
            var extra = rec.Slice(46 + nameLen, extraLen);
            while (extra.Length >= 4) {
                ushort id = BinaryPrimitives.ReadUInt16LittleEndian(extra);
                int size = BinaryPrimitives.ReadUInt16LittleEndian(extra[2..]);
                if (4 + size > extra.Length) break;
                if (id == 0x0001) {
                    var z = extra.Slice(4, size);
                    if (usize == uint.MaxValue && z.Length >= 8) { usize = (long) BinaryPrimitives.ReadUInt64LittleEndian(z); z = z[8..]; }
                    if (csize == uint.MaxValue && z.Length >= 8) { csize = (long) BinaryPrimitives.ReadUInt64LittleEndian(z); z = z[8..]; }
                    if (offset == uint.MaxValue && z.Length >= 8) { offset = (long) BinaryPrimitives.ReadUInt64LittleEndian(z); }
                }

                extra = extra[(4 + size)..];
            }

            if (csize < 0 || usize < 0 || offset < 0 || offset >= length) throw new InvalidDataException($"Invalid sizes for zip entry '{name}'.");
            entries.Add(new CentralEntry(name, flags, method, crc, csize, usize, offset, madeBy, externalAttributes));
            p += 46 + nameLen + extraLen + commentLen;
        }

        return entries;
    }

    public static void ExtractToDirectory(string inputFile, string outputDirectory, bool expandSymlinks, Action<int>? progress, int maxParallelism,
        CancellationToken cancelToken)
    {
        progress ??= _ => { };
        IoUtil.DeleteFileOrDirectoryHard(outputDirectory);
        var destRoot = Directory.CreateDirectory(outputDirectory).FullName;
        if (!destRoot.EndsWith(Path.DirectorySeparatorChar)) destRoot += Path.DirectorySeparatorChar;

        var entries = ReadCentralDirectory(inputFile);

        // later entries with the same destination overwrite earlier ones
        var byDestination = new Dictionary<string, (CentralEntry Entry, string Path)>(StringComparer.FromComparison(VelopackRuntimeInfo.PathStringComparison));
        foreach (var e in entries) {
            var dest = Path.GetFullPath(Path.Combine(destRoot, SanitizeEntryFilePath(e.Name)));
            if (!dest.StartsWith(destRoot, VelopackRuntimeInfo.PathStringComparison)) throw new IOException("IO_ExtractingResultsInOutside");
            if ((e.Flags & 1) != 0) throw new NotSupportedException($"Zip entry '{e.Name}' is encrypted.");
            byDestination.Remove(dest);
            byDestination[dest] = (e, dest);
        }

        var symlinks = byDestination.Values.Where(x => x.Entry.Name.EndsWith(ZstdZip.SymlinkExtension, StringComparison.Ordinal)).ToArray();
        var regular = byDestination.Values
            .Where(x => !x.Entry.Name.EndsWith(ZstdZip.SymlinkExtension, StringComparison.Ordinal))
            .OrderByDescending(x => x.Entry.CompressedSize)
            .ToArray();

        long totalBytes = Math.Max(1, entries.Sum(e => e.CompressedSize));
        long doneBytes = 0;
        int lastPercent = -1;
        object progressLock = new();

        void ReportDone(long bytes)
        {
            var done = Interlocked.Add(ref doneBytes, bytes);
            var percent = (int) Math.Min(100, done * 100 / totalBytes);
            lock (progressLock) {
                if (percent > lastPercent) {
                    lastPercent = percent;
                    progress(percent);
                }
            }
        }

        try {
            Parallel.ForEach(
                regular,
                new ParallelOptions { MaxDegreeOfParallelism = maxParallelism, CancellationToken = cancelToken },
                () => new FileStream(inputFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1 << 16),
                (item, _, zip) => {
                    ExtractEntry(zip, item.Entry, item.Path);
                    ReportDone(item.Entry.CompressedSize);
                    return zip;
                },
                zip => zip.Dispose());
        } catch (AggregateException ae) {
            ExceptionDispatchInfo.Capture(ae.Flatten().InnerExceptions[0]).Throw();
        }

        // links last, their targets have to exist first
        if (symlinks.Length > 0) {
            using var zip = new FileStream(inputFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1 << 16);
            foreach (var (entry, dest) in symlinks.OrderBy(x => x.Entry.Name, StringComparer.Ordinal)) {
                cancelToken.ThrowIfCancellationRequested();
                if (expandSymlinks) {
                    var linkPath = dest.Substring(0, dest.Length - ZstdZip.SymlinkExtension.Length);
                    Directory.CreateDirectory(Path.GetDirectoryName(linkPath)!);
                    var targetPath = Encoding.UTF8.GetString(ReadEntryBytes(zip, entry));
                    var absolute = Path.GetFullPath(Path.Combine(Path.GetDirectoryName(linkPath)!, targetPath));
                    if (!PathUtil.IsFileInDirectory(absolute, outputDirectory)) {
                        throw new IOException("IO_SymlinkTargetNotInDirectory");
                    }

                    SymbolicLink.Create(linkPath, absolute, true, true);
                } else {
                    ExtractEntry(zip, entry, dest);
                }

                ReportDone(entry.CompressedSize);
            }
        }

        if (lastPercent < 100) progress(100);
    }

    internal static string SanitizeEntryFilePath(string entryPath) => entryPath.Replace('\0', '_');

    internal static byte[] ReadEntryBytes(FileStream zip, CentralEntry entry)
    {
        if (entry.UncompressedSize > int.MaxValue) throw new InvalidDataException($"Zip entry '{entry.Name}' is too large to read into memory.");
        var ms = new MemoryStream((int) entry.UncompressedSize);
        DecodeEntry(zip, entry, ms);
        return ms.ToArray();
    }

    private static void ExtractEntry(FileStream zip, CentralEntry entry, string dest)
    {
        if (Path.GetFileName(dest).Length == 0) {
            if (entry.UncompressedSize != 0) throw new IOException("IO_DirectoryNameWithData");
            Directory.CreateDirectory(dest);
            return;
        }

        Directory.CreateDirectory(Path.GetDirectoryName(dest)!);
        var options = new FileStreamOptions {
            Mode = FileMode.Create,
            Access = FileAccess.Write,
            Share = FileShare.None,
            BufferSize = 0,
            PreallocationSize = entry.UncompressedSize,
        };
        using var output = new FileStream(dest, options);
        DecodeEntry(zip, entry, output);
    }

    /// <summary>Offset of the entry's compressed bytes, read from its local header.</summary>
    internal static long GetDataOffset(FileStream zip, CentralEntry entry)
    {
        Span<byte> header = stackalloc byte[30];
        zip.Position = entry.LocalHeaderOffset;
        zip.ReadExactly(header);
        if (BinaryPrimitives.ReadUInt32LittleEndian(header) != 0x04034b50) {
            throw new InvalidDataException($"Invalid local header for zip entry '{entry.Name}'.");
        }

        long dataStart = entry.LocalHeaderOffset + 30
                         + BinaryPrimitives.ReadUInt16LittleEndian(header[26..])
                         + BinaryPrimitives.ReadUInt16LittleEndian(header[28..]);
        if (dataStart + entry.CompressedSize > zip.Length) throw new InvalidDataException($"Zip entry '{entry.Name}' is truncated.");
        return dataStart;
    }

    internal static void DecodeEntry(FileStream zip, CentralEntry entry, Stream output)
    {
        zip.Position = GetDataOffset(zip, entry);
        using var raw = new BoundedReadStream(zip, entry.CompressedSize);
        using Stream decoder = entry.Method switch {
            ZstdZip.MethodStored => raw,
            ZstdZip.MethodDeflate => new DeflateStream(raw, CompressionMode.Decompress, leaveOpen: true),
            ZstdZip.MethodZstd => new DecompressionStream(raw, IoChunk, checkEndOfStream: true, leaveOpen: true),
            _ => throw new NotSupportedException($"Zip entry '{entry.Name}' uses unsupported compression method {entry.Method}."),
        };

        var crc = new Crc32();
        var buffer = ArrayPool<byte>.Shared.Rent(IoChunk);
        long total = 0;
        try {
            int n;
            while ((n = decoder.Read(buffer, 0, buffer.Length)) > 0) {
                total += n;
                if (total > entry.UncompressedSize) break;
                crc.Append(buffer.AsSpan(0, n));
                output.Write(buffer, 0, n);
            }
        } finally {
            ArrayPool<byte>.Shared.Return(buffer);
        }

        if (total != entry.UncompressedSize) {
            throw new InvalidDataException($"Zip entry '{entry.Name}' decompressed to the wrong size ({total}, expected {entry.UncompressedSize}).");
        }

        if (crc.GetCurrentHashAsUInt32() != entry.Crc) {
            throw new InvalidDataException($"Zip entry '{entry.Name}' failed its CRC-32 check.");
        }
    }

    /// <summary>Reads at most <c>length</c> bytes from the current position of a stream it does not own.</summary>
    private sealed class BoundedReadStream(Stream inner, long length) : Stream
    {
        private long _remaining = length;

        public override bool CanRead => true;
        public override bool CanSeek => false;
        public override bool CanWrite => false;
        public override long Length => length;
        public override long Position { get => length - _remaining; set => throw new NotSupportedException(); }

        public override int Read(byte[] buffer, int offset, int count) => Read(buffer.AsSpan(offset, count));

        public override int Read(Span<byte> buffer)
        {
            if (_remaining <= 0) return 0;
            if (buffer.Length > _remaining) buffer = buffer[..(int) _remaining];
            int n = inner.Read(buffer);
            if (n == 0) throw new EndOfStreamException();
            _remaining -= n;
            return n;
        }

        public override void Flush() { }
        public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
        public override void SetLength(long value) => throw new NotSupportedException();
        public override void Write(byte[] buffer, int offset, int count) => throw new NotSupportedException();
    }
}
