using CraftPilot.AgentSetup;

namespace CraftPilot.AgentSetup.Tests;

/// <summary>
/// Processläget (docs/RUNTIME-NODE-PROCESS-DESKTOP.md): panelen startar agenten
/// som en barnprocess och sätter miljön. Testerna rör inga filer och startar
/// ingen process — bara sökvägar och env-strängar.
/// </summary>
public sealed class ProcessAgentLayoutTests
{
    private static ProcessAgentLayout Layout(string? install = null) =>
        ProcessAgentLayout.Create(
            install ?? Path.Combine(Path.GetTempPath(), "CraftPilot Agent"),
            Path.Combine(Path.GetTempPath(), "servers"));

    [Fact]
    public void BuildEnvironment_uses_process_runtime_and_no_docker_paths()
    {
        var layout = Layout();

        var env = layout.BuildEnvironment();

        Assert.Equal("process", env["CRAFTPILOT_RUNTIME_KIND"]);
        Assert.Equal("https://craftpilot.se", env["CRAFTPILOT_MASTER_URL"]);
        Assert.Equal(layout.DataDirectory, env["CRAFTPILOT_SERVER_DATA_ROOT"]);
        Assert.Equal(layout.StateDirectory, env["CRAFTPILOT_AGENT_STATE_DIR"]);
        Assert.Equal(layout.FrpcExecutable, env["CRAFTPILOT_FRPC_BIN"]);

        // Compose-volymerna hör till Docker-läget och får inte läcka in.
        Assert.DoesNotContain("CRAFTPILOT_HOST_DATA_DIR", env.Keys);
        Assert.DoesNotContain("CRAFTPILOT_DOCKER_SERVER_DATA_ROOT", env.Keys);
    }

    [Fact]
    public void BuildEnvironment_turns_the_tunnel_on_and_sftp_off_by_default()
    {
        var env = Layout().BuildEnvironment();

        // Utan tunnel är en processnod bara spelbar på samma dator, och en
        // processnod har ingen SFTPGo-container.
        Assert.Equal("enabled", env["CRAFTPILOT_TUNNEL"]);
        Assert.Equal("false", env["CRAFTPILOT_SFTP_ENABLED"]);
    }

    [Fact]
    public void BuildEnvironment_can_turn_the_tunnel_off()
    {
        var env = Layout().BuildEnvironment(tunnelEnabled: false);

        Assert.Equal("disabled", env["CRAFTPILOT_TUNNEL"]);
    }

    [Fact]
    public void BuildEnvironment_rejects_a_poll_interval_the_agent_refuses()
    {
        var layout = Layout();

        Assert.Throws<ArgumentOutOfRangeException>(() => layout.BuildEnvironment(pollSeconds: 1));
        Assert.Throws<ArgumentOutOfRangeException>(() => layout.BuildEnvironment(pollSeconds: 500));
        Assert.Equal("5", layout.BuildEnvironment(pollSeconds: 5)["CRAFTPILOT_POLL_SECONDS"]);
    }

    [Fact]
    public void Files_live_under_the_install_directory()
    {
        var install = Path.Combine(Path.GetTempPath(), "CraftPilot", "Agent");
        var layout = Layout(install);

        Assert.Equal(Path.Combine(install, "craftpilot-agent.exe"), layout.AgentExecutable);
        Assert.Equal(Path.Combine(install, "frpc.exe"), layout.FrpcExecutable);
        Assert.Equal(Path.Combine(install, "state"), layout.StateDirectory);
        Assert.Equal(Path.Combine(install, "agent.log"), layout.LogPath);
    }

    [Fact]
    public void Create_rejects_relative_paths()
    {
        Assert.Throws<ArgumentException>(() => ProcessAgentLayout.Create("Agent", Path.GetTempPath()));
        Assert.Throws<ArgumentException>(() => ProcessAgentLayout.Create(Path.GetTempPath(), "servers"));
        Assert.Throws<ArgumentException>(() => ProcessAgentLayout.Create(" ", Path.GetTempPath()));
    }

    [Fact]
    public void MissingExecutable_names_the_file_that_is_absent()
    {
        var layout = Layout(Path.Combine(Path.GetTempPath(), "does-not-exist-craftpilot"));

        Assert.False(layout.IsReady);
        Assert.Equal(layout.AgentExecutable, layout.MissingExecutable());
    }
}
