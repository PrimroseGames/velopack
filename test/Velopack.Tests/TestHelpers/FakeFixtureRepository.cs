using System.Text;
using Velopack.Core;
using Velopack.Logging;
using Velopack.Sources;
using Velopack.Util;

namespace Velopack.Tests.TestHelpers;

internal class FakeFixtureRepository : IFileDownloader
{
    private readonly VelopackAssetFeed _releases;
    private readonly string _releasesName;

    public FakeFixtureRepository(string pkgId, string channel = null)
    {
        _releasesName = CoreUtil.GetVeloReleaseIndexName(channel);
        var releases = new SimpleFileSource(new DirectoryInfo(PathHelper.GetFixturesDir()))
            .GetReleaseFeed(NullVelopackLogger.Instance, null, null).GetAwaiterResult().Assets
            .Where(r => r.FileName.StartsWith(pkgId))
            .ToArray();
        _releases = new VelopackAssetFeed { Assets = releases };
    }

    public Task<byte[]> DownloadBytes(string url, IDictionary<string, string> headers = null, double timeout = 30)
    {
        if (url.Contains($"/{_releasesName}?")) {
            return Task.FromResult(Encoding.UTF8.GetBytes(SimpleJson.SerializeObject(_releases)));
        }

        return Task.FromResult(File.ReadAllBytes(GetFixtureFor(url)));
    }

    public Task DownloadFile(string url, string targetFile, Action<int> progress, IDictionary<string, string> headers = null, double timeout = 30,
        CancellationToken token = default)
    {
        File.Copy(GetFixtureFor(url), targetFile);
        // fsync to ensure data is flushed to disk before UpdateMac reads the file in a separate process.
        using (var fs = new FileStream(targetFile, FileMode.Open, FileAccess.ReadWrite, FileShare.None)) {
            fs.Flush(true);
        }
        progress(25);
        progress(50);
        progress(75);
        progress(100);
        return Task.CompletedTask;
    }

    public Task<string> DownloadString(string url, IDictionary<string, string> headers = null, double timeout = 30)
    {
        if (url.Contains($"/{_releasesName}?")) {
            return Task.FromResult(SimpleJson.SerializeObject(_releases));
        }

        throw new NotSupportedException("FakeFixtureRepository doesn't have: " + url);
    }

    private string GetFixtureFor(string url)
    {
        var rel = _releases.Assets.FirstOrDefault(r => url.EndsWith(r.FileName));
        if (rel == null)
            throw new Exception("Fake release not found: " + url);

        var filePath = PathHelper.GetFixture(rel.FileName);
        if (!File.Exists(filePath)) {
            throw new NotSupportedException("FakeFixtureRepository doesn't have: " + rel.FileName);
        }

        return filePath;
    }
}
