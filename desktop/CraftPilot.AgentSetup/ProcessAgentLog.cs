using System.Globalization;
using System.Text.RegularExpressions;

namespace CraftPilot.AgentSetup;

/// <summary>JRE-steget som panelen visar på Java-kortet.</summary>
public static class JavaStates
{
    /// <summary>Agenten har inte startat, eller har inte hunnit logga något än.</summary>
    public const string Unknown = "unknown";

    /// <summary>Agenten hämtar Java innan den anmäler sig.</summary>
    public const string Installing = "installing";

    /// <summary>Minst en JRE fungerar och rapporteras till mastern.</summary>
    public const string Ready = "ready";

    /// <summary>Nedladdningen misslyckades; agenten anmäler sig utan Java.</summary>
    public const string Failed = "failed";
}

/// <summary>Tunnelläget som panelen visar på Tunnel-kortet.</summary>
public static class TunnelStates
{
    public const string Unknown = "unknown";
    public const string Pending = "pending";
    public const string Running = "running";
    public const string Off = "off";
    public const string Failed = "failed";
}

/// <summary>
/// Det panelen kan läsa ur agentens egen logg i processläget.
///
/// Agenten skriver JRE-steget, claim-koden och frpc-läget till stdout, som
/// panelen fångar i <c>agent.log</c>. Det finns ingen annan lokal väg: state
/// innehåller credential och tunnel-token men inte dessa lägen, och masterns
/// svar kräver nodens autentisering. Tolkningen är ren och testas utan
/// processer och utan filer.
/// </summary>
public sealed record ProcessAgentLog(
    string? ClaimCode,
    bool EnrollmentCompleted,
    string? NodeName,
    IReadOnlyList<int> JavaMajors,
    bool JavaFailed,
    string TunnelState)
{
    public static ProcessAgentLog Empty { get; } = new(null, false, null, [], false, TunnelStates.Unknown);

    private const string JavaInstalledMarker = "java runtimes available";
    private const string JavaFailedMarker = "java runtime could not be installed";
    private const string FrpcMissingMarker = "is frpc installed?";

    private static readonly Regex JavaMajorsPattern = new(
        @"java_versions=\[(?<majors>[0-9,\s]*)\]",
        RegexOptions.CultureInvariant);

    private static readonly (string Marker, string State)[] TunnelMarkers =
    [
        ("tunnel is off", TunnelStates.Off),
        ("frpc started", TunnelStates.Running),
        ("frpc exited", TunnelStates.Failed),
        (FrpcMissingMarker, TunnelStates.Failed),
    ];

    public static ProcessAgentLog Parse(string? log)
    {
        if (string.IsNullOrWhiteSpace(log))
        {
            return Empty;
        }

        var text = ClaimCodeParser.StripAnsi(log);

        // Samma ordningsregel som Docker-läget: en kod som skrivits ut efter
        // den senaste slutförda anslutningen gäller.
        var pending = ClaimCodeParser.ExtractPending(text);
        var completed = pending is null &&
            text.Contains(ClaimCodeParser.CompletedMarker, StringComparison.OrdinalIgnoreCase);

        return new ProcessAgentLog(
            pending,
            completed,
            NodeNameParser.Extract(text),
            ParseJavaMajors(text),
            text.Contains(JavaFailedMarker, StringComparison.OrdinalIgnoreCase),
            ParseTunnel(text));
    }

    private static IReadOnlyList<int> ParseJavaMajors(string text)
    {
        var matches = JavaMajorsPattern.Matches(text);
        if (matches.Count == 0)
        {
            return [];
        }

        var majors = new SortedSet<int>();
        foreach (var value in matches[^1].Groups["majors"].Value.Split(',', StringSplitOptions.RemoveEmptyEntries))
        {
            if (int.TryParse(value.Trim(), NumberStyles.Integer, CultureInfo.InvariantCulture, out var major) &&
                major > 0)
            {
                majors.Add(major);
            }
        }

        return majors.Reverse().ToArray();
    }

    private static string ParseTunnel(string text)
    {
        var state = TunnelStates.Unknown;
        var latest = -1;

        foreach (var (marker, value) in TunnelMarkers)
        {
            var at = text.LastIndexOf(marker, StringComparison.OrdinalIgnoreCase);
            if (at > latest)
            {
                latest = at;
                state = value;
            }
        }

        return state;
    }
}
