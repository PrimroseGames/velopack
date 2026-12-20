#nullable enable
using System.Text;
using Velopack.Logging;
using Velopack.Util;

namespace Velopack.Packaging.Compression;

/// <summary>
/// One entry of a package zip: a file on disk, bytes in memory, or a directory (name ending in '/').
/// </summary>
public sealed class ZstdZipEntry
{
    private static readonly UTF8Encoding Utf8NoBom = new(false);

    public string Name { get; }

    public string? SourcePath { get; }

    public byte[]? Data { get; }

    public bool IsDirectory => Name.EndsWith('/');

    /// <summary>Unix permission bits recorded in the archive, or null to record none.</summary>
    public int? UnixMode { get; }

    internal bool IsDirectorySymlink { get; private init; }

    /// <summary>Written uncompressed whatever its name.</summary>
    internal bool StoredOnly { get; private init; }

    /// <summary>An entry of another zip whose compressed bytes are copied as they are.</summary>
    internal (string ZipFile, ZstdZipReader.CentralEntry Entry)? RawSource { get; private init; }

    private ZstdZipEntry(string name, string? sourcePath, byte[]? data, int? unixMode)
    {
        ZstdZip.ValidateEntryName(name);
        Name = name;
        SourcePath = sourcePath;
        Data = data;
        UnixMode = unixMode;
    }

    public static ZstdZipEntry FromFile(string name, string sourcePath, int? unixMode = null)
    {
        if (name.EndsWith('/')) throw new ArgumentException($"File entry name '{name}' must not end with '/'.", nameof(name));
        return new ZstdZipEntry(name, sourcePath ?? throw new ArgumentNullException(nameof(sourcePath)), null, unixMode);
    }

    public static ZstdZipEntry FromBytes(string name, byte[] data, int? unixMode = null)
    {
        if (name.EndsWith('/')) throw new ArgumentException($"File entry name '{name}' must not end with '/'.", nameof(name));
        return new ZstdZipEntry(name, null, data ?? throw new ArgumentNullException(nameof(data)), unixMode);
    }

    /// <summary>A UTF-8 (no BOM) text entry.</summary>
    public static ZstdZipEntry FromText(string name, string text, int? unixMode = null) =>
        FromBytes(name, Utf8NoBom.GetBytes(text), unixMode);

    public static ZstdZipEntry Directory(string name, int? unixMode = null)
    {
        if (!name.EndsWith('/')) name += "/";
        return new ZstdZipEntry(name, null, null, unixMode);
    }

    internal static ZstdZipEntry Symlink(string name, string target, bool isDirectory, int? unixMode) =>
        new(name, null, Utf8NoBom.GetBytes(target), unixMode) { IsDirectorySymlink = isDirectory };

    internal static ZstdZipEntry StoredFile(string name, string sourcePath) =>
        new(name, sourcePath ?? throw new ArgumentNullException(nameof(sourcePath)), null, null) { StoredOnly = true };

    internal static ZstdZipEntry Raw(string zipFile, ZstdZipReader.CentralEntry entry) =>
        new(entry.Name, null, null, entry.UnixMode) { RawSource = (zipFile, entry) };
}

/// <summary>Options for <see cref="ZstdZip.Write"/>.</summary>
public sealed class ZstdZipWriterOptions
{
    /// <summary>Zstandard compression level for entries that are not kept as Deflate.</summary>
    public int Level { get; set; } = ZstdZip.DefaultLevel;

    /// <summary>Number of entries compressed at once.</summary>
    public int MaxParallelism { get; set; } = Environment.ProcessorCount;

    /// <summary>Bytes of entry data that may be held in memory at once (input plus compressed output).</summary>
    public long MemoryBudget { get; set; } = 1L << 30;

    /// <summary>Files larger than this are compressed by several threads into a temporary file instead of memory.</summary>
    internal long LargeEntryThreshold { get; set; } = 32L << 20;

    /// <summary>Sizes and offsets at or above this are written as zip64.</summary>
    internal long Zip64Threshold { get; set; } = uint.MaxValue;

    /// <summary>Entry counts at or above this are written as zip64.</summary>
    internal int Zip64CountThreshold { get; set; } = ushort.MaxValue;
}

/// <summary>
/// Reads and writes package zips whose payload is Zstandard (zip method 93). Entries the C# library reads with
/// System.IO.Compression stay Deflate: everything outside lib/, plus lib/app/Squirrel.exe and lib/app/sq.version. The package's
/// own text entries, lib/app/sq.manifest and lib/app/sq.delta, are Deflate too.
/// </summary>
public static class ZstdZip
{
    public const int DefaultLevel = 9;

    public const int MinLevel = 1;

    public const int MaxLevel = 22;

    public const string SymlinkExtension = ".__symlink";

    internal const ushort MethodStored = 0;
    internal const ushort MethodDeflate = 8;
    internal const ushort MethodZstd = 93;

    /// <summary>Delta package entry describing the patches, lib/app/sq.delta.</summary>
    public const string DeltaEntryName = "lib/app/pkg.delta";

    /// <summary>True if the entry must be Deflate so that System.IO.Compression can read it.</summary>
    public static bool RequiresDeflate(string entryName) =>
        !entryName.StartsWith("lib/", StringComparison.Ordinal)
        || entryName == CoreUtil.UpdaterEntryName
        || entryName == "lib/app/" + CoreUtil.SpecVersionFileName
        || entryName == FileManifest.EntryName
        || entryName == DeltaEntryName;

    /// <summary>Writes the entries, in the order given, to a new zip at <paramref name="outputFile"/>.</summary>
    public static void Write(string outputFile, IReadOnlyList<ZstdZipEntry> entries, ZstdZipWriterOptions? options = null,
        Action<int>? progress = null, IVelopackLogger? logger = null, CancellationToken cancelToken = default)
    {
        options ??= new ZstdZipWriterOptions();
        logger?.Debug($"Compressing {entries.Count} entries to '{outputFile}' (zstd level {options.Level}, {options.MaxParallelism} threads)...");
        new ZstdZipWriter(outputFile, entries, options, progress, writeManifest: false, cancelToken).Run();
    }

    public static Task WriteAsync(string outputFile, IReadOnlyList<ZstdZipEntry> entries, ZstdZipWriterOptions? options = null,
        Action<int>? progress = null, IVelopackLogger? logger = null, CancellationToken cancelToken = default) =>
        Task.Run(() => Write(outputFile, entries, options, progress, logger, cancelToken), cancelToken);

    /// <summary>
    /// Writes a full package: the entries in the order given, then lib/app/sq.manifest listing every lib/app/ file with the
    /// SHA-256 taken while the file was read for compression.
    /// </summary>
    public static void WritePackage(string outputFile, IReadOnlyList<ZstdZipEntry> entries, ZstdZipWriterOptions? options = null,
        Action<int>? progress = null, IVelopackLogger? logger = null, CancellationToken cancelToken = default)
    {
        if (entries.Any(e => e.Name == FileManifest.EntryName)) {
            throw new ArgumentException($"'{FileManifest.EntryName}' is written by the packager and must not be given as an entry.", nameof(entries));
        }

        if (entries.Any(e => e.RawSource != null)) throw new ArgumentException("A full package is written from files and bytes only.", nameof(entries));

        options ??= new ZstdZipWriterOptions();
        logger?.Debug($"Compressing {entries.Count} entries to '{outputFile}' (zstd level {options.Level}, {options.MaxParallelism} threads)...");
        new ZstdZipWriter(outputFile, entries, options, progress, writeManifest: true, cancelToken).Run();
    }

    public static Task WritePackageAsync(string outputFile, IReadOnlyList<ZstdZipEntry> entries, ZstdZipWriterOptions? options = null,
        Action<int>? progress = null, IVelopackLogger? logger = null, CancellationToken cancelToken = default) =>
        Task.Run(() => WritePackage(outputFile, entries, options, progress, logger, cancelToken), cancelToken);

    /// <summary>Zips a directory the way a package is laid out: symlinks become '.__symlink' entries, empty directories get entries.</summary>
    public static void CreateFromDirectory(string outputFile, string directory, ZstdZipWriterOptions? options = null,
        Action<int>? progress = null, IVelopackLogger? logger = null, CancellationToken cancelToken = default)
    {
        var entries = EnumerateDirectory(directory, "", followSymlinks: false);
        SortEntries(entries);
        Write(outputFile, entries, options, progress, logger, cancelToken);
    }

    public static Task CreateFromDirectoryAsync(string outputFile, string directory, ZstdZipWriterOptions? options = null,
        Action<int>? progress = null, IVelopackLogger? logger = null, CancellationToken cancelToken = default) =>
        Task.Run(() => CreateFromDirectory(outputFile, directory, options, progress, logger, cancelToken), cancelToken);

    /// <summary>
    /// Deletes <paramref name="outputDirectory"/> and extracts the zip into it, in parallel, verifying each entry's CRC-32.
    /// '.__symlink' entries are extracted last, as links if <paramref name="expandSymlinks"/> is set and as files otherwise.
    /// </summary>
    public static void ExtractToDirectory(IVelopackLogger? logger, string inputFile, string outputDirectory, bool expandSymlinks = false,
        Action<int>? progress = null, int maxParallelism = 0, CancellationToken cancelToken = default)
    {
        logger?.Debug($"Extracting '{inputFile}' to '{outputDirectory}'...");
        if (maxParallelism <= 0) maxParallelism = Environment.ProcessorCount;
        ZstdZipReader.ExtractToDirectory(inputFile, outputDirectory, expandSymlinks, progress, maxParallelism, cancelToken);
    }

    /// <summary>Sorts entries into the canonical package order (ordinal by name).</summary>
    public static void SortEntries(List<ZstdZipEntry> entries) => entries.Sort((a, b) => string.CompareOrdinal(a.Name, b.Name));

    /// <summary>
    /// Lists the entries for the contents of <paramref name="root"/>, named <paramref name="prefix"/> + relative path.
    /// With <paramref name="followSymlinks"/> links are read through as their targets; without it each link inside the
    /// tree becomes a '.__symlink' entry holding its relative target. A directory with no children gets a directory entry.
    /// </summary>
    public static List<ZstdZipEntry> EnumerateDirectory(string root, string prefix, bool followSymlinks)
    {
        var rootInfo = new DirectoryInfo(root);
        if (!rootInfo.Exists) {
            throw new ArgumentException("Source directory does not exist: " + rootInfo.FullName);
        }

        if (prefix.Length > 0 && !prefix.EndsWith('/')) prefix += "/";
        var rootFull = rootInfo.FullName;
        var result = new List<ZstdZipEntry>();
        bool recordModes = !VelopackRuntimeInfo.IsWindows;

        void Walk(DirectoryInfo dir, string dirPrefix)
        {
            var files = new List<FileInfo>();
            var dirs = new List<DirectoryInfo>();
            foreach (var fsi in dir.EnumerateFileSystemInfos()) {
                if (fsi is DirectoryInfo d) dirs.Add(d);
                else if (fsi is FileInfo f) files.Add(f);
            }

            if (files.Count == 0 && dirs.Count == 0) {
                if (dirPrefix.Length > 0) result.Add(ZstdZipEntry.Directory(dirPrefix, recordModes ? 0b111_101_101 : null));
                return;
            }

            foreach (var f in files.OrderBy(f => f.Name, StringComparer.Ordinal)) {
                var name = dirPrefix + f.Name;
                if (!followSymlinks && SymbolicLink.Exists(f.FullName)) {
                    result.Add(CreateSymlinkEntry(f.FullName, name, rootFull, false, recordModes));
                } else {
                    result.Add(ZstdZipEntry.FromFile(name, f.FullName, recordModes ? GetUnixMode(f.FullName) : null));
                }
            }

            foreach (var d in dirs.OrderBy(d => d.Name, StringComparer.Ordinal)) {
                var name = dirPrefix + d.Name;
                if (!followSymlinks && SymbolicLink.Exists(d.FullName)) {
                    result.Add(CreateSymlinkEntry(d.FullName, name, rootFull, true, recordModes));
                } else {
                    Walk(d, name + "/");
                }
            }
        }

        Walk(rootInfo, prefix);
        return result;
    }

    private static ZstdZipEntry CreateSymlinkEntry(string path, string name, string root, bool isDirectory, bool recordModes)
    {
        if (!PathUtil.IsFileInDirectory(SymbolicLink.GetTarget(path, relative: false), root)) {
            throw new IOException("IO_SymlinkTargetNotInDirectory");
        }

        var target = SymbolicLink.GetTarget(path, relative: true).Replace(Path.DirectorySeparatorChar, '/');
        if (isDirectory) target += "/";
        return ZstdZipEntry.Symlink(name + SymlinkExtension, target, isDirectory, recordModes ? 0b110_100_100 : null);
    }

    private static int? GetUnixMode(string path)
    {
        if (OperatingSystem.IsWindows()) return null;
        return (int) File.GetUnixFileMode(path);
    }

    internal static void ValidateEntryName(string name)
    {
        if (String.IsNullOrEmpty(name)) throw new ArgumentException("Entry name must not be empty.");
        if (name[0] == '/' || name.Contains('\\')) throw new ArgumentException($"Entry name '{name}' must be relative and use '/' separators.");
        if (Encoding.UTF8.GetByteCount(name) > ushort.MaxValue) throw new ArgumentException($"Entry name '{name}' is too long.");
    }
}
