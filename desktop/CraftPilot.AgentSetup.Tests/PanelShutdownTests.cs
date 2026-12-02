using Xunit;

namespace CraftPilot.AgentSetup.Tests;

// Panelens avslut måste stoppa agentprocessen. I Windows överlever en
// barnprocess sin förälder, så utan den här kopplingen fortsätter noden köra
// osynligt efter att panelen stängts — det var felet den skarpa körningen
// avslöjade (steg 7 i testplanen).
public sealed class PanelShutdownTests
{
    [Fact]
    public void Agenten_stoppas_nar_panelen_avslutas()
    {
        using var stopping = new CancellationTokenSource();
        var stops = 0;

        PanelShutdown.StopAgentOnExit(stopping.Token, () => stops++);

        Assert.Equal(0, stops);

        stopping.Cancel();

        Assert.Equal(1, stops);
    }

    [Fact]
    public void Redan_avslutad_panel_stoppar_agenten_direkt()
    {
        using var stopping = new CancellationTokenSource();
        stopping.Cancel();
        var stops = 0;

        // Panelen kan hinna stoppa innan kopplingen sätts; då ska återkallelsen
        // köras på en gång i stället för att agenten lämnas kvar.
        PanelShutdown.StopAgentOnExit(stopping.Token, () => stops++);

        Assert.Equal(1, stops);
    }

    [Fact]
    public void Avslut_utan_koerande_agent_goer_inget()
    {
        var settingsPath = Path.Combine(
            Path.GetTempPath(),
            $"craftpilot-panel-settings-{Guid.NewGuid():N}.json");
        var service = new AgentSetupService(new SetupSession(), new PanelSettingsStore(settingsPath));

        // Ingen agentprocess finns i testet: anropet får varken kasta eller
        // röra läget. Upprepade anrop är också ofarliga.
        service.StopOwnedAgentOnExit();
        service.StopOwnedAgentOnExit();

        Assert.False(File.Exists(settingsPath));
    }
}
