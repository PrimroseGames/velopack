using Microsoft.Extensions.Logging;
using Velopack.Core;
using Velopack.NuGet;
using Velopack.Util;

namespace Velopack.Packaging;

public class ReleaseEntryHelper
{
    private readonly string _outputDir;
    private readonly ILogger _logger;
    private readonly string _channel;
    private Dictionary<string, List<VelopackAsset>> _releases;

    private ReleaseEntryHelper(string outputDir, string channel, ILogger logger, Dictionary<string, List<VelopackAsset>> releases)
    {
        _outputDir = outputDir;
        _logger = logger;
        _channel = channel;
        _releases = releases;
    }

    public static async Task<ReleaseEntryHelper> CreateAsync(string outputDir, string channel, ILogger logger, RuntimeOs os)
    {
        channel ??= DefaultName.GetDefaultChannel(os);
        var releases = await GetReleasesFromDirAsync(outputDir).ConfigureAwait(false);
        return new ReleaseEntryHelper(outputDir, channel, logger, releases);
    }

    private static async Task<Dictionary<string, List<VelopackAsset>>> GetReleasesFromDirAsync(string dir)
    {
        var rel = new Dictionary<string, List<VelopackAsset>>(StringComparer.OrdinalIgnoreCase);
        foreach (var releaseFile in Directory.EnumerateFiles(dir, "*.nupkg")) {
            var zip = new ZipPackage(releaseFile);
            var ch = zip.Channel ?? DefaultName.GetDefaultChannel(VelopackRuntimeInfo.SystemOs);
            if (!rel.ContainsKey(ch))
                rel[ch] = new List<VelopackAsset>();
            rel[ch].Add(await VelopackAsset.FromZipPackageGenerateChecksumAsync(zip).ConfigureAwait(false));
        }

        return rel;
    }

    public bool DoesSimilarVersionExist(SemanticVersion version)
    {
        if (!_releases.ContainsKey(_channel) || !_releases[_channel].Any())
            return false;
        foreach (var release in _releases[_channel]) {
            if (version <= release.Version) {
                return true;
            }
        }

        return false;
    }

    public ReleasePackage GetPreviousFullRelease(SemanticVersion version)
    {
        var releases = _releases.ContainsKey(_channel) ? _releases[_channel] : null;
        if (releases == null || !releases.Any()) return null;
        var entry = releases
            .Where(x => x.Type == VelopackAssetType.Full)
            .Where(x => x.Version < version)
            .OrderByDescending(x => x.Version)
            .FirstOrDefault();
        if (entry == null) return null;
        var file = Path.Combine(_outputDir, entry.FileName);
        return new ReleasePackage(file);
    }

    public VelopackAsset GetLatestFullRelease()
    {
        var releases = _releases.ContainsKey(_channel) ? _releases[_channel] : null;
        if (releases == null || !releases.Any()) return null;
        return releases.Where(z => z.Type == VelopackAssetType.Full).MaxByPolyfill(z => z.Version).First();
    }

    public IEnumerable<VelopackAsset> GetLatestAssets()
    {
        if (!_releases.ContainsKey(_channel) || !_releases[_channel].Any())
            return Enumerable.Empty<VelopackAsset>();

        var latest = _releases[_channel].MaxByPolyfill(x => x.Version).First();
        _logger.Info($"Latest release: {latest.FileName}");

        var assets = _releases[_channel]
            .Where(x => x.Version == latest.Version)
            .OrderByDescending(x => x.Version)
            .ThenBy(x => x.Type)
            .ToArray();

        foreach (var asset in assets) {
            _logger.Info($"    Discovered asset: {asset.FileName}");
        }

        return assets;
    }

    public static async Task UpdateReleaseFilesAsync(string outputDir, ILogger log)
    {
        var releases = await GetReleasesFromDirAsync(outputDir).ConfigureAwait(false);
        foreach (var kvp in releases) {
            var indexPath = Path.Combine(outputDir, CoreUtil.GetVeloReleaseIndexName(kvp.Key));
            var feed = new VelopackAssetFeed() {
                Assets = kvp.Value.OrderByDescending(v => v.Version).ThenBy(v => v.Type).ToArray(),
            };
            File.WriteAllText(indexPath, GetAssetFeedJson(feed));
        }
    }

    public static IEnumerable<VelopackAsset> MergeAssets(IEnumerable<VelopackAsset> priority, IEnumerable<VelopackAsset> secondary)
    {
#if NET6_0_OR_GREATER
        return priority.Concat(secondary).DistinctBy(x => x.FileName);
#else
        return priority.Concat(secondary).GroupBy(x => x.FileName).Select(g => g.First());
#endif
    }

    public static string GetAssetFeedJson(VelopackAssetFeed feed)
    {
        return SimpleJson.SerializeObject(feed);
    }
}