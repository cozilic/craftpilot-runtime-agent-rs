using CraftPilot.AgentSetup;

namespace CraftPilot.AgentSetup.Tests;

/// <summary>
/// Lägesvalet: okända värden faller tillbaka på Docker, och valet plus
/// processlägets serverdatamapp överlever en omstart av panelen.
/// </summary>
public sealed class RuntimeModeTests
{
    [Theory]
    [InlineData(null, RuntimeModes.Docker)]
    [InlineData("", RuntimeModes.Docker)]
    [InlineData("docker", RuntimeModes.Docker)]
    [InlineData("PROCESS", RuntimeModes.Process)]
    [InlineData(" process ", RuntimeModes.Process)]
    [InlineData("något-annat", RuntimeModes.Docker)]
    public void Normalize_falls_back_to_docker(string? value, string expected)
    {
        Assert.Equal(expected, RuntimeModes.Normalize(value));
    }

    [Fact]
    public void IsProcess_only_accepts_the_process_value()
    {
        Assert.True(RuntimeModes.IsProcess("process"));
        Assert.False(RuntimeModes.IsProcess("docker"));
        Assert.False(RuntimeModes.IsProcess(null));
    }

    [Fact]
    public void The_mode_and_the_process_data_directory_are_remembered()
    {
        var path = Path.Combine(Path.GetTempPath(), $"craftpilot-mode-{Guid.NewGuid():N}.json");
        try
        {
            var store = new PanelSettingsStore(path);
            Assert.Equal(RuntimeModes.Docker, store.Load().RuntimeMode);
            Assert.Null(store.Load().ProcessDataDirectory);

            store.SaveRuntimeMode(RuntimeModes.Process);
            store.SaveProcessDataDirectory(@"C:\Users\du\CraftPilot\servers");

            var reloaded = new PanelSettingsStore(path).Load();
            Assert.Equal(RuntimeModes.Process, reloaded.RuntimeMode);
            Assert.Equal(@"C:\Users\du\CraftPilot\servers", reloaded.ProcessDataDirectory);

            store.SaveRuntimeMode(null);
            store.SaveProcessDataDirectory("  ");
            Assert.Equal(RuntimeModes.Docker, store.Load().RuntimeMode);
            Assert.Null(store.Load().ProcessDataDirectory);
        }
        finally
        {
            if (File.Exists(path))
            {
                File.Delete(path);
            }
        }
    }

    [Fact]
    public void A_process_node_has_its_own_status_fields()
    {
        var status = new StatusResponse
        {
            RuntimeMode = RuntimeModes.Process,
            Process = new ProcessStatus
            {
                AgentReady = true,
                JavaState = JavaStates.Ready,
                JavaVersions = [21, 17],
                TunnelState = TunnelStates.Running,
            },
        };

        Assert.Equal(RuntimeModes.Process, status.RuntimeMode);
        Assert.Equal(new[] { 21, 17 }, status.Process!.JavaVersions);
        Assert.Equal(TunnelStates.Running, status.Process.TunnelState);
    }
}
