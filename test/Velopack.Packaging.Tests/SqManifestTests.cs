using System.IO.Compression;
using System.Security.Cryptography;
using System.Text;
using Velopack.Packaging.Compression;
using Velopack.Util;

namespace Velopack.Packaging.Tests;

public class SqManifestTests
{
    private const string H1 = "0000000000000000000000000000000000000000000000000000000000000001";
    private const string H2 = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

    private static byte[] Text(string s) => new UTF8Encoding(false).GetBytes(s);

    private static string Hex(byte[] data) => Convert.ToHexString(SHA256.HashData(data)).ToLowerInvariant();

    [Fact]
    public void CreateSortsByUtf8AndRoundTrips()
    {
        var manifest = SqManifest.Create([
            new SqManifestEntry("b.txt", 3, H1),
            new SqManifestEntry("\U0001F680.bin", 1, H2),
            new SqManifestEntry("\uFF01.bin", 2, H2),
            new SqManifestEntry("a/b/c.dll", 1234567890123, H1),
            new SqManifestEntry("Squirrel.exe", 0, H2),
        ]);

        // UTF-8 byte order puts U+FF01 (EF BC 81) before U+1F680 (F0 9F 9A 80), unlike UTF-16 ordinal order
        Assert.Equal(new[] { "Squirrel.exe", "a/b/c.dll", "b.txt", "\uFF01.bin", "\U0001F680.bin" }, manifest.Entries.Select(e => e.Path));

        var expected = "sqmanifest 1\n"
                       + $"{H2}\t0\tSquirrel.exe\n"
                       + $"{H1}\t1234567890123\ta/b/c.dll\n"
                       + $"{H1}\t3\tb.txt\n"
                       + $"{H2}\t2\t\uFF01.bin\n"
                       + $"{H2}\t1\t\U0001F680.bin\n";
        Assert.Equal(Text(expected), manifest.Bytes);
        Assert.Equal(Hex(manifest.Bytes), manifest.Sha256);

        var parsed = SqManifest.Parse(manifest.Bytes);
        Assert.Equal(manifest.Entries, parsed.Entries);
        Assert.Equal(manifest.Bytes, parsed.Bytes);
        Assert.Equal(manifest.Sha256, parsed.Sha256);
        Assert.True(parsed.TryGet("a/b/c.dll", out var e));
        Assert.Equal(1234567890123, e.Size);
        Assert.False(parsed.TryGet("missing", out _));
    }

    [Fact]
    public void EmptyManifestIsJustTheHeader()
    {
        var manifest = SqManifest.Create([]);
        Assert.Equal(Text("sqmanifest 1\n"), manifest.Bytes);
        Assert.Empty(SqManifest.Parse(manifest.Bytes).Entries);
    }

    [Theory]
    [InlineData("sqmanifest 2\n")]
    [InlineData("sqmanifest 1")]
    [InlineData("\uFEFFsqmanifest 1\n")]
    [InlineData("sqmanifest 1\r\n")]
    [InlineData("sqmanifest 1\n\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\n")]
    [InlineData("sqmanifest 1\n" + H1 + " 1 a.txt\n")]
    [InlineData("sqmanifest 1\nABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789\t1\ta.txt\n")]
    [InlineData("sqmanifest 1\n000000000000000000000000000000000000000000000000000000000000001\t1\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "0\t1\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t-1\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t+1\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t01\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1x\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t99999999999999999999\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\t\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\tb.txt\n" + H1 + "\t1\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\ta.txt\n" + H1 + "\t1\ta.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\t../a.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\ta/../../b.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\t./a.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\t/a.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\ta//b.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\ta/\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\ta\\b.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\tC:/a.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\ta.txt:stream\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\ta\tb.txt\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\tsq.manifest\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\tsq.delta\n")]
    [InlineData("sqmanifest 1\n" + H1 + "\t1\ta\n" + H1 + "\t1\ta/b.txt\n")]
    public void ParseRejectsMalformedManifests(string text)
    {
        Assert.Throws<InvalidDataException>(() => SqManifest.Parse(Text(text)));
    }

    [Fact]
    public void ParseRejectsInvalidUtf8()
    {
        var bytes = Text("sqmanifest 1\n" + H1 + "\t1\ta.txt\n");
        bytes[^3] = 0xFF;
        Assert.Throws<InvalidDataException>(() => SqManifest.Parse(bytes));
    }

    [Theory]
    [InlineData("../a.txt")]
    [InlineData("/a.txt")]
    [InlineData("a\\b.txt")]
    [InlineData("sq.manifest")]
    [InlineData("a\nb")]
    public void CreateRejectsUnsafePaths(string path)
    {
        Assert.Throws<InvalidDataException>(() => SqManifest.Create([new SqManifestEntry(path, 1, H1)]));
    }

    [Fact]
    public void CreateRejectsDuplicatesAndBadHashes()
    {
        Assert.Throws<InvalidDataException>(() => SqManifest.Create([new SqManifestEntry("a", 1, H1), new SqManifestEntry("a", 2, H2)]));
        Assert.Throws<InvalidDataException>(() => SqManifest.Create([new SqManifestEntry("a", 1, H1.ToUpperInvariant().Replace('0', 'F'))]));
        Assert.Throws<InvalidDataException>(() => SqManifest.Create([new SqManifestEntry("a", -1, H1)]));
    }

    [Fact]
    public void FullPackageEndsWithManifestOfItsAppFiles()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var app = Path.Combine(temp, "app");
        Directory.CreateDirectory(Path.Combine(app, "nested", "deeper"));
        Directory.CreateDirectory(Path.Combine(app, "empty_dir"));

        var rnd = new Random(42);
        byte[] Random(int n)
        {
            var b = new byte[n];
            rnd.NextBytes(b);
            return b;
        }

        File.WriteAllBytes(Path.Combine(app, "Squirrel.exe"), Random(100_000));
        File.WriteAllText(Path.Combine(app, "sq.version"), "<package />");
        File.WriteAllBytes(Path.Combine(app, "empty.bin"), []);
        File.WriteAllText(Path.Combine(app, "small.txt"), String.Concat(Enumerable.Repeat("compress me ", 1000)));
        // above the large-entry threshold: hashed while streamed, compressed to a temp file
        File.WriteAllText(Path.Combine(app, "nested", "large.txt"), String.Concat(Enumerable.Repeat("large text body ", 400_000)));
        // above the threshold and incompressible: hashed while streamed, then stored from the source
        File.WriteAllBytes(Path.Combine(app, "nested", "deeper", "large_random.bin"), Random(5 << 20));
        File.WriteAllText(Path.Combine(app, "nested", "ユーザー_🚀.txt"), "unicode");

        var entries = new List<ZstdZipEntry> {
            ZstdZipEntry.FromText("App.nuspec", "<package />"),
            ZstdZipEntry.FromText("_rels/.rels", "<Relationships />"),
            ZstdZipEntry.FromBytes("lib/app/inline.bin", Random(1000)),
        };
        entries.AddRange(ZstdZip.EnumerateDirectory(app, "lib/app/", followSymlinks: true));
        ZstdZip.SortEntries(entries);

        var pkg = Path.Combine(temp, "App-1.0.0-full.nupkg");
        ZstdZip.WritePackage(pkg, entries, new ZstdZipWriterOptions { LargeEntryThreshold = 4L << 20 });

        var central = ZstdZipReader.ReadCentralDirectory(pkg);
        Assert.Equal(SqManifest.EntryName, central[^1].Name);
        Assert.Equal(ZstdZip.MethodDeflate, central[^1].Method);
        Assert.Equal(central.Take(central.Count - 1).Select(e => e.Name).Order(StringComparer.Ordinal), central.Take(central.Count - 1).Select(e => e.Name));

        var manifest = SqManifest.ReadFromPackage(pkg);
        Assert.NotNull(manifest);

        using (var archive = ZipFile.OpenRead(pkg)) {
            using var s = archive.GetEntry(SqManifest.EntryName)!.Open();
            var ms = new MemoryStream();
            s.CopyTo(ms);
            Assert.Equal(manifest.Bytes, ms.ToArray());
        }

        var expectedFiles = Directory.EnumerateFiles(app, "*", SearchOption.AllDirectories)
            .Select(f => (Path: Path.GetRelativePath(app, f).Replace('\\', '/'), Data: File.ReadAllBytes(f)))
            .Append((Path: "inline.bin", Data: entries.Single(e => e.Name == "lib/app/inline.bin").Data!))
            .ToDictionary(x => x.Path, x => x.Data);

        Assert.Equal(expectedFiles.Keys.Order(StringComparer.Ordinal), manifest.Entries.Select(e => e.Path).Order(StringComparer.Ordinal));
        foreach (var e in manifest.Entries) {
            Assert.Equal(expectedFiles[e.Path].Length, e.Size);
            Assert.Equal(Hex(expectedFiles[e.Path]), e.Sha256);
        }

        // every lib/app file entry is listed, nothing else is
        var appFiles = central.Where(e => e.Name.StartsWith("lib/app/") && !e.Name.EndsWith('/') && e.Name != SqManifest.EntryName)
            .Select(e => e.Name.Substring(8)).Order(StringComparer.Ordinal);
        Assert.Equal(appFiles, manifest.Entries.Select(e => e.Path).Order(StringComparer.Ordinal));

        // the same manifest comes out of hashing the package's entries
        Assert.Equal(manifest.Bytes, SqManifest.DeriveFromPackage(pkg).Bytes);
    }

    [Fact]
    public void WritePackageRejectsAGivenManifest()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var pkg = Path.Combine(temp, "x.nupkg");
        Assert.Throws<ArgumentException>(() => ZstdZip.WritePackage(pkg, [ZstdZipEntry.FromText(SqManifest.EntryName, "sqmanifest 1\n")]));
        Assert.False(File.Exists(pkg));
    }

    [Fact]
    public void PlainWriteHasNoManifest()
    {
        using var _ = TempUtil.GetTempDirectory(out var temp);
        var zip = Path.Combine(temp, "x.nupkg");
        ZstdZip.Write(zip, [ZstdZipEntry.FromText("lib/app/a.txt", "a")]);
        Assert.Null(SqManifest.ReadFromPackage(zip));
    }
}
