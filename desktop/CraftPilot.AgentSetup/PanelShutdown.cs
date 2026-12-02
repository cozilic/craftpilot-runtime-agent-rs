namespace CraftPilot.AgentSetup;

/// <summary>
/// Panelens avslut. I processläget startar panelen <c>craftpilot-agent.exe</c>
/// som en barnprocess, och i Windows överlever en barnprocess sin förälder. Utan
/// den här kopplingen fortsätter noden köra osynligt när panelen stängs, med
/// agentens Job Object och JVM:arna kvar — panelen ser då ut att vara avslutad
/// medan servern fortfarande är igång.
///
/// Kopplingen ligger på <c>ApplicationStopping</c>, så trayens Avsluta,
/// <c>POST /api/quit</c> och Ctrl+C går samma väg. Docker-läget har ingen
/// barnprocess; där finns inget att stoppa.
/// </summary>
public static class PanelShutdown
{
    /// <summary>
    /// Kör <paramref name="stopAgent"/> när panelen avslutas. Anropas en gång
    /// per panelkörning, innan panelen börjar ta emot anrop.
    /// </summary>
    public static void StopAgentOnExit(CancellationToken applicationStopping, Action stopAgent)
    {
        ArgumentNullException.ThrowIfNull(stopAgent);

        // Redan avbruten token (panelen hann stoppa) kör återkallelsen direkt —
        // det är rätt: agenten ska inte lämnas kvar.
        applicationStopping.Register(stopAgent);
    }
}
