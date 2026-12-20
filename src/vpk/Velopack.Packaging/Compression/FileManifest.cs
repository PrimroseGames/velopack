#nullable enable
using System.Security.Cryptography;
using System.Text;

namespace Velopack.Packaging.Compression;

/// <summary>One file of a package's app directory: its path below lib/app/, size and SHA-256.</summary>
public sealed record FileManifestEntry(string Path, long Size, string Sha256);

/// <summary>
/// The list of files under lib/app/ of a full package (lib/app/sq.manifest): a 'sqmanifest 1' line, then one
/// '&lt;sha256 hex&gt;\t&lt;size&gt;\t&lt;path&gt;' line per file, sorted by the UTF-8 bytes of the path.
/// </summary>
public sealed class FileManifest
{
    public const string FileName = "pkg.manifest";

    public const string EntryName = "lib/app/" + FileName;

    private const string DeltaFileName = "pkg.delta";

    private const string Header = "pkgmanifest 1";

    private static readonly UTF8Encoding StrictUtf8 = new(false, true);

    private readonly Dictionary<string, FileManifestEntry> _byPath;

    public IReadOnlyList<FileManifestEntry> Entries { get; }

    /// <summary>The manifest as it is stored in a package.</summary>
    public byte[] Bytes { get; }

    /// <summary>Lowercase hex SHA-256 of <see cref="Bytes"/>.</summary>
    public string Sha256 { get; }

    private FileManifest(List<FileManifestEntry> entries, byte[] bytes)
    {
        Entries = entries;
        Bytes = bytes;
        Sha256 = ToHex(SHA256.HashData(bytes));
        _byPath = new Dictionary<string, FileManifestEntry>(entries.Count, StringComparer.Ordinal);
        foreach (var e in entries) _byPath.Add(e.Path, e);

        foreach (var e in entries) {
            for (int slash = e.Path.LastIndexOf('/'); slash > 0; slash = e.Path.LastIndexOf('/', slash - 1)) {
                var folder = e.Path.Substring(0, slash);
                if (_byPath.ContainsKey(folder)) throw new InvalidDataException($"Manifest lists '{folder}' as a file and as the folder of '{e.Path}'.");
            }
        }
    }

    public bool TryGet(string path, out FileManifestEntry entry) => _byPath.TryGetValue(path, out entry!);

    /// <summary>Sorts and validates the entries and serializes them.</summary>
    public static FileManifest Create(IEnumerable<FileManifestEntry> entries)
    {
        var list = entries.ToList();
        list.Sort((a, b) => CompareUtf8(a.Path, b.Path));

        var sb = new StringBuilder(Header.Length + 1 + list.Count * 96);
        sb.Append(Header).Append('\n');
        for (int i = 0; i < list.Count; i++) {
            var e = list[i];
            ValidatePath(e.Path);
            if (!IsLowerHex(e.Sha256)) throw new InvalidDataException($"Manifest hash for '{e.Path}' is not 64 lowercase hex digits.");
            if (e.Size < 0) throw new InvalidDataException($"Manifest size for '{e.Path}' is negative.");
            if (i > 0 && CompareUtf8(list[i - 1].Path, e.Path) == 0) throw new InvalidDataException($"Manifest lists '{e.Path}' twice.");
            sb.Append(e.Sha256).Append('\t').Append(e.Size.ToString(System.Globalization.CultureInfo.InvariantCulture)).Append('\t').Append(e.Path).Append('\n');
        }

        return new FileManifest(list, StrictUtf8.GetBytes(sb.ToString()));
    }

    /// <summary>Parses a manifest, rejecting anything that is not in its exact canonical form.</summary>
    public static FileManifest Parse(byte[] bytes)
    {
        string text;
        try {
            text = StrictUtf8.GetString(bytes);
        } catch (DecoderFallbackException ex) {
            throw new InvalidDataException("Manifest is not valid UTF-8.", ex);
        }

        if (text.Length > 0 && text[0] == '\uFEFF') throw new InvalidDataException("Manifest must not start with a byte order mark.");
        if (text.Contains('\r')) throw new InvalidDataException("Manifest must use '\\n' line ends.");
        if (!text.EndsWith('\n')) throw new InvalidDataException("Manifest must end with a newline.");

        var lines = text.Substring(0, text.Length - 1).Split('\n');
        if (lines[0] != Header) throw new InvalidDataException($"Manifest header is '{lines[0]}', expected '{Header}'.");

        var entries = new List<FileManifestEntry>(lines.Length - 1);
        for (int i = 1; i < lines.Length; i++) {
            var line = lines[i];
            int t1 = line.IndexOf('\t');
            int t2 = t1 < 0 ? -1 : line.IndexOf('\t', t1 + 1);
            if (t2 < 0) throw new InvalidDataException($"Manifest line {i + 1} does not have three tab-separated fields.");

            var hash = line.Substring(0, t1);
            var sizeText = line.Substring(t1 + 1, t2 - t1 - 1);
            var path = line.Substring(t2 + 1);

            if (!IsLowerHex(hash)) throw new InvalidDataException($"Manifest line {i + 1}: hash is not 64 lowercase hex digits.");
            if (sizeText.Length == 0 || sizeText.Length > 19 || !sizeText.All(char.IsAsciiDigit) || (sizeText.Length > 1 && sizeText[0] == '0')
                || !long.TryParse(sizeText, System.Globalization.NumberStyles.None, System.Globalization.CultureInfo.InvariantCulture, out var size)) {
                throw new InvalidDataException($"Manifest line {i + 1}: '{sizeText}' is not a size.");
            }

            try {
                ValidatePath(path);
            } catch (InvalidDataException ex) {
                throw new InvalidDataException($"Manifest line {i + 1}: {ex.Message}", ex);
            }

            if (entries.Count > 0) {
                int c = CompareUtf8(entries[^1].Path, path);
                if (c == 0) throw new InvalidDataException($"Manifest lists '{path}' twice.");
                if (c > 0) throw new InvalidDataException($"Manifest is not sorted: '{path}' follows '{entries[^1].Path}'.");
            }

            entries.Add(new FileManifestEntry(path, size, hash));
        }

        return new FileManifest(entries, bytes);
    }

    /// <summary>Reads lib/app/sq.manifest out of a package, decoding only that entry. Null if the package has none.</summary>
    public static FileManifest? ReadFromPackage(string packageFile)
    {
        using var zip = new FileStream(packageFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1);
        return ReadFromPackage(zip, ZstdZipReader.ReadCentralDirectory(zip));
    }

    internal static FileManifest? ReadFromPackage(FileStream zip, IReadOnlyList<ZstdZipReader.CentralEntry> centralDirectory)
    {
        var entry = centralDirectory.LastOrDefault(e => e.Name == EntryName);
        if (entry.Name == null) return null;
        return Parse(ZstdZipReader.ReadEntryBytes(zip, entry));
    }

    /// <summary>
    /// Builds the manifest of a package that has none by decoding and hashing each of its lib/app/ files, without writing them to disk.
    /// </summary>
    public static FileManifest DeriveFromPackage(string packageFile, int maxParallelism = 0, CancellationToken cancelToken = default)
    {
        if (maxParallelism <= 0) maxParallelism = Environment.ProcessorCount;
        var files = ZstdZipReader.ReadCentralDirectory(packageFile)
            .Where(e => e.Name.StartsWith("lib/app/", StringComparison.Ordinal) && !e.Name.EndsWith('/') && e.Name != EntryName)
            .ToArray();

        var result = new FileManifestEntry[files.Length];
        try {
            Parallel.For(
                0,
                files.Length,
                new ParallelOptions { MaxDegreeOfParallelism = maxParallelism, CancellationToken = cancelToken },
                () => new FileStream(packageFile, FileMode.Open, FileAccess.Read, FileShare.Read, 1 << 16),
                (i, _, zip) => {
                    var e = files[i];
                    using var hash = new HashingStream();
                    ZstdZipReader.DecodeEntry(zip, e, hash);
                    result[i] = new FileManifestEntry(e.Name.Substring("lib/app/".Length), e.UncompressedSize, ToHex(hash.GetHash()));
                    return zip;
                },
                zip => zip.Dispose());
        } catch (AggregateException ae) {
            System.Runtime.ExceptionServices.ExceptionDispatchInfo.Capture(ae.Flatten().InnerExceptions[0]).Throw();
        }

        return Create(result);
    }

    /// <summary>Compares paths by their UTF-8 bytes, which is Unicode code point order.</summary>
    public static int CompareUtf8(string a, string b)
    {
        int n = Math.Min(a.Length, b.Length);
        for (int i = 0; i < n; i++) {
            char x = a[i], y = b[i];
            if (x == y) continue;
            // a surrogate (a code point above U+FFFF) sorts after every other UTF-16 unit
            bool sx = char.IsSurrogate(x), sy = char.IsSurrogate(y);
            if (sx != sy) return sx ? 1 : -1;
            return x < y ? -1 : 1;
        }

        return a.Length.CompareTo(b.Length);
    }

    internal static void ValidatePath(string path)
    {
        if (String.IsNullOrEmpty(path)) throw new InvalidDataException("Manifest path is empty.");
        if (path[0] == '/') throw new InvalidDataException($"Manifest path '{path}' is absolute.");
        if (path.Contains('\\')) throw new InvalidDataException($"Manifest path '{path}' contains a backslash.");
        if (path.Any(char.IsControl)) throw new InvalidDataException($"Manifest path '{path}' contains a control character.");
        // also rules out drive letters and alternate data streams
        if (path.Contains(':')) throw new InvalidDataException($"Manifest path '{path}' contains a colon.");
        if (path == FileName || path == DeltaFileName) throw new InvalidDataException($"The manifest must not list '{path}'.");
        foreach (var segment in path.Split('/')) {
            if (segment.Length == 0 || segment == "." || segment == "..") throw new InvalidDataException($"Manifest path '{path}' is not a plain relative file path.");
        }
    }

    internal static string ToHex(byte[] hash) => Convert.ToHexString(hash).ToLowerInvariant();

    private static bool IsLowerHex(string s) => s.Length == 64 && s.All(c => c is >= '0' and <= '9' or >= 'a' and <= 'f');

    private sealed class HashingStream : Stream
    {
        private readonly IncrementalHash _hash = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);

        public byte[] GetHash() => _hash.GetHashAndReset();

        public override bool CanRead => false;
        public override bool CanSeek => false;
        public override bool CanWrite => true;
        public override long Length => throw new NotSupportedException();
        public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }
        public override void Write(byte[] buffer, int offset, int count) => _hash.AppendData(buffer, offset, count);
        public override void Write(ReadOnlySpan<byte> buffer) => _hash.AppendData(buffer);
        public override void Flush() { }
        public override int Read(byte[] buffer, int offset, int count) => throw new NotSupportedException();
        public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
        public override void SetLength(long value) => throw new NotSupportedException();

        protected override void Dispose(bool disposing)
        {
            if (disposing) _hash.Dispose();
            base.Dispose(disposing);
        }
    }
}
