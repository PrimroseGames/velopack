using Velopack.Packaging.Abstractions;
using Velopack.Packaging.Compression;

namespace Velopack.Packaging.Unix.Commands;

public class OsxPackOptions : OsxBundleOptions, IPackOptions
{
    public RID TargetRuntime { get; set; }

    public string ReleaseNotes { get; set; }

    public DeltaMode DeltaMode { get; set; } = DeltaMode.BestSpeed;

    public int ZstdLevel { get; set; } = ZstdZip.DefaultLevel;

    public bool NoInst { get; set; }

    public bool NoPortable { get; set; }

    /// <summary>The portable package is a disk image showing the app beside a link to Applications, not a zip.</summary>
    public bool Dmg { get; set; }

    public string InstWelcome { get; set; }

    public string InstReadme { get; set; }

    public string InstLicense { get; set; }

    public string InstConclusion { get; set; }

    public string SignAppIdentity { get; set; }

    public string SignInstallIdentity { get; set; }

    public string SignEntitlements { get; set; }
    
    public bool SignDisableDeep { get; set; }

    public string NotaryProfile { get; set; }

    public string Keychain { get; set; }

    public string Channel { get; set; }

    public string Exclude { get; set; } = @".*\.pdb";

    public bool NoDefaultExclude { get; set; }
}
