using System.Globalization;

namespace CraftPilot.AgentSetup;

/// <summary>
/// Filerna och miljön för en Docker-fri nod (processläge).
///
/// Panelen startar <c>craftpilot-agent.exe</c> som en barnprocess i stället för
/// en container: agenten äger sedan JRE:n, servrarna och frpc. Layouten är ren —
/// inga filsystemsanrop och ingen process — så den kan testas utan Windows och
/// utan en agent på disk.
///
/// Se docs/RUNTIME-NODE-PROCESS-DESKTOP.md i CraftPilot-repot.
/// </summary>
public sealed class ProcessAgentLayout
{
    public const string AgentExecutableName = "craftpilot-agent.exe";
    public const string FrpcExecutableName = "frpc.exe";
    public const string StateDirectoryName = "state";
    public const string LogFileName = "agent.log";

    private ProcessAgentLayout(string installDirectory, string dataDirectory)
    {
        InstallDirectory = installDirectory;
        DataDirectory = dataDirectory;
    }

    /// <summary>Panelen äger den här katalogen (binärer, state, logg).</summary>
    public string InstallDirectory { get; }

    /// <summary>Användarens valda mapp för serverdata.</summary>
    public string DataDirectory { get; }

    public string AgentExecutable => Path.Combine(InstallDirectory, AgentExecutableName);

    public string FrpcExecutable => Path.Combine(InstallDirectory, FrpcExecutableName);

    public string StateDirectory => Path.Combine(InstallDirectory, StateDirectoryName);

    public string LogPath => Path.Combine(InstallDirectory, LogFileName);

    /// <summary>
    /// Båda sökvägarna måste vara absoluta: agenten gör dem till
    /// <c>CRAFTPILOT_SERVER_DATA_ROOT</c> respektive <c>CRAFTPILOT_AGENT_STATE_DIR</c>
    /// och vägrar relativa värden.
    /// </summary>
    public static ProcessAgentLayout Create(string installDirectory, string dataDirectory)
    {
        return new ProcessAgentLayout(
            RequireAbsolute(installDirectory, nameof(installDirectory)),
            RequireAbsolute(dataDirectory, nameof(dataDirectory)));
    }

    /// <summary>
    /// Miljön agenten startar med. Tunnel på och SFTP av är default: en
    /// processnod har ingen publik adress och ingen SFTPGo-container, så utan
    /// tunneln vore den bara spelbar på samma dator.
    /// </summary>
    public IReadOnlyDictionary<string, string> BuildEnvironment(
        string masterUrl = MasterUrl.Default,
        bool tunnelEnabled = true,
        int pollSeconds = 5)
    {
        if (string.IsNullOrWhiteSpace(masterUrl))
        {
            throw new ArgumentException("masterUrl must not be empty", nameof(masterUrl));
        }

        if (pollSeconds is < 5 or > 120)
        {
            throw new ArgumentOutOfRangeException(nameof(pollSeconds), "pollSeconds must be 5-120");
        }

        return new Dictionary<string, string>(StringComparer.Ordinal)
        {
            ["CRAFTPILOT_RUNTIME_KIND"] = "process",
            ["CRAFTPILOT_MASTER_URL"] = masterUrl,
            ["CRAFTPILOT_SERVER_DATA_ROOT"] = DataDirectory,
            ["CRAFTPILOT_AGENT_STATE_DIR"] = StateDirectory,
            // Sökvägen går direkt till Command::new i agenten, aldrig genom ett
            // shell, så ett mellanslag i användarnamnet är ofarligt.
            ["CRAFTPILOT_FRPC_BIN"] = FrpcExecutable,
            ["CRAFTPILOT_TUNNEL"] = tunnelEnabled ? "enabled" : "disabled",
            ["CRAFTPILOT_SFTP_ENABLED"] = "false",
            ["CRAFTPILOT_POLL_SECONDS"] = pollSeconds.ToString(CultureInfo.InvariantCulture),
            ["RUST_LOG"] = "info",
        };
    }

    /// <summary>
    /// Sant när båda binärerna finns. Panelen säger vilken som saknas i stället
    /// för att starta en agent som dör på en gång.
    /// </summary>
    public bool IsReady => File.Exists(AgentExecutable) && File.Exists(FrpcExecutable);

    public string? MissingExecutable()
    {
        if (!File.Exists(AgentExecutable))
        {
            return AgentExecutable;
        }

        return File.Exists(FrpcExecutable) ? null : FrpcExecutable;
    }

    private static string RequireAbsolute(string value, string name)
    {
        if (string.IsNullOrWhiteSpace(value) || !Path.IsPathFullyQualified(value))
        {
            throw new ArgumentException($"{name} must be an absolute path", name);
        }

        return Path.GetFullPath(value);
    }
}
